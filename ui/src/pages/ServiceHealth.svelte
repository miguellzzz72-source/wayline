<script lang="ts">
  // REQ: OBS-040, OBS-045, API-012 (ADR-225) — the Service health page: one verdict, five signals, then the evidence over time
  // (resolution, nodes, upstreams) and what changed. It reads one overview (`GET /api/v1/health/overview`), at most once every
  // 30 s while the tab is visible (`lib/health/overview.svelte.ts`), and works out nothing of its own: every level, tone and
  // verdict is a field of the answer, and every sentence is written from a code and its parameters (`lib/health/says.ts`).
  // `#/health?range=1h|6h|24h|7d`.
  import { tick, untrack } from 'svelte';
  import SmoothChart from '../lib/dash/SmoothChart.svelte';
  import BreakerBadge from '../lib/components/BreakerBadge.svelte';
  import ErrorNote from '../lib/components/ErrorNote.svelte';
  import HelpButton from '../lib/components/HelpButton.svelte';
  import StatusGlyph from '../lib/health/StatusGlyph.svelte';
  import StateStrip from '../lib/health/StateStrip.svelte';
  import StripAxis from '../lib/health/StripAxis.svelte';
  import { OverviewStore, TimedOut, UnreadableAnswer } from '../lib/health/overview.svelte';
  import {
    RANGES,
    TRANSPORT,
    firstBucket,
    hasData,
    hasSome,
    levelTone,
    nowAndPeak,
    nowAndPeakClients,
    padBool,
    padNull,
    parseRange,
    planSeries,
    shareSeries,
    stateTone,
    sumSeries,
    upstreamKey,
    when,
    type Range,
  } from '../lib/health/shape';
  import { checkWord, clientCount, clientsTile, estimate, missingWord, reasonAsCoded, roleWord, say, stateHint, stateWord, type Said } from '../lib/health/says';
  import type { RawSeries } from '../lib/dash/smooth';
  import type { Marker } from '../lib/annotations.svelte';
  import { route, navigate } from '../lib/router.svelte';
  import { clock, duration, endsAt, num, pct, rate, short } from '../lib/format';
  import { keyed } from '../lib/keys';
  import { appLink } from '../lib/routes';
  import { own, tr } from '../lib/i18n';
  const { t, tn } = tr('serviceHealth');

  // ---- What the page holds and when it asks (a request when it opens, then every 30 s; see the store)
  const range = $derived(parseRange(route.params.get('range')));
  const store = new OverviewStore(untrack(() => range));
  $effect(() => untrack(() => store.open()));
  $effect(() => {
    const r = range;
    untrack(() => store.show(r));
  });
  const go = (r: Range) => navigate('/health', { range: r }, true);

  // The verdict and the five signals are read from the newest answer held, of any range; the evidence under them (charts, rows,
  // changes) from the answer of the range shown. A range that is not held yet waits in its evidence and leaves the verdict alone.
  const verdict = $derived(store.newest?.answer ?? null);
  const common = $derived(verdict?.common ?? null);
  const verdictFull = $derived(verdict?.kind === 'full' ? verdict.o : null);
  const status = $derived(common?.status ?? null);
  const sig = $derived(common?.signals ?? null);
  const firstLoad = $derived(verdict === null);
  const answer = $derived(store.held[range]?.answer ?? null);
  const full = $derived(answer?.kind === 'full' ? answer.o : null);
  /** The range shown has no answer and the last request failed: said where its evidence would be, over the verdict that stays. */
  const rangeFailed = $derived(!firstLoad && answer === null && !store.loading && store.error != null);

  // ---- Words
  const rangeWord: Record<Range, string> = { '1h': t('1 h'), '6h': t('6 h'), '24h': t('24 h'), '7d': t('7 d') };
  const levelWord: Record<string, string> = { healthy: t('Healthy'), degraded: t('Degraded'), severe: t('Severe'), unknown: t('Unknown') };
  const levelText = (level: string) => own(levelWord, level) ?? level;
  /** The server's English in an element of its own, so a screen reader and the browser read it as English. */
  const lang = (x: Said) => (x.en ? 'en' : undefined);

  // The change markers every chart shows, from the answer's events.
  const events = $derived(answer?.events ?? []);
  const markers = $derived<Marker[]>(
    events.map((e) => ({ time: e.tMs / 1000, kind: e.kind, summary: say(e, 'event').text, href: e.href ?? undefined, nodes: e.node ? [e.node] : [] })),
  );

  // ---- The five signals (every level is the server's)
  // `fold`: the tile's chart is in the fold of lesser charts (on a phone), which the tile opens.
  type Cell = { key: string; id: string; fold: boolean; label: string; level: string | null; value: string; subs: Said[]; aria: string };
  const cells = $derived.by((): Cell[] => {
    const label = { res: t('Resolution'), lat: t('Latency p95'), nodes: t('Nodes'), ups: t('Upstreams'), cli: t('Active clients') };
    const mk = (key: string, id: string, l: string, level: string | null, value: string, given: (string | Said)[], fold = false): Cell => {
      const subs = given.map((x): Said => (typeof x === 'string' ? { text: x, en: false } : x));
      const sub = subs.map((x) => x.text).join('; ');
      const aria = !sig ? t('{label}: {value}', { label: l, value }) : level ? t('{label}: {value}, {sub} ({level})', { label: l, value, sub, level: levelText(level) }) : t('{label}: {value}, {sub}', { label: l, value, sub });
      return { key, id, fold, label: l, level, value, subs, aria };
    };
    if (!sig) {
      return [mk('resolution', 'mon-resolution', label.res, null, '–', []), mk('latency', 'mon-lat', label.lat, null, '–', [], true), mk('nodes', 'mon-nodes', label.nodes, null, '–', []), mk('upstreams', 'mon-upstreams', label.ups, null, '–', []), mk('clients', 'mon-cli', label.cli, null, '–', [], true)];
    }
    const r = sig.resolution;
    const noQueries = r.successPct == null || r.queries === 0;
    const resolution = mk(
      'resolution',
      'mon-resolution',
      label.res,
      r.level,
      noQueries ? '–' : pct(r.successPct, 2),
      noQueries ? [t('no queries in the last 5 minutes')] : [t('answered without error'), ...(r.queries < r.minQueries ? [t('too few queries to judge ({queries} in 5 min)', { queries: num(r.queries) })] : [])],
    );
    const l = sig.latency;
    const latency = mk(
      'latency',
      'mon-lat',
      label.lat,
      l.level,
      l.p95Ms == null ? '–' : estimate(l.p95Ms),
      l.p95Ms == null ? [t('no recent answers')] : [t('p50 {p50}', { p50: estimate(l.p50Ms) }), ...(l.targetMs != null && l.targetPct != null ? [t('objective: {targetPct}% under {targetMs} ms', { targetPct: num(l.targetPct), targetMs: num(l.targetMs) })] : [])],
      true,
    );
    const n = sig.nodes;
    const worst = [
      n.notAnswering > 0 ? t('{n} not answering', { n: n.notAnswering }) : '',
      n.unreachable > 0 ? t('{n} not heard from', { n: n.unreachable }) : '',
      n.noContact > 0 ? tn('{n} link problem', '{n} link problems', n.noContact, { n: n.noContact }) : '',
      n.maintenance > 0 ? t('{n} in maintenance', { n: n.maintenance }) : '',
    ].filter(Boolean);
    const nodes = mk('nodes', 'mon-nodes', label.nodes, n.level, t('{n} of {total}', { n: n.answering, total: n.total }), worst.length ? worst.slice(0, 2) : [t('answering')]);
    const u = sig.upstreams;
    const benchedRows = (verdictFull?.upstreams ?? []).filter((x) => x.configured && !x.folded && x.breaker !== 'closed');
    const benchedSub =
      u.benched === 0
        ? t('healthy')
        : verdictFull && benchedRows.length === u.benched && benchedRows.length <= 2
          ? t('{names} benched', { names: benchedRows.map((x) => x.name).join(', ') })
          : t('{n} benched', { n: u.benched });
    const upstreams = mk('upstreams', 'mon-upstreams', label.ups, u.level, u.total === 0 ? '–' : t('{n} of {total}', { n: u.healthy, total: u.total }), u.total === 0 ? [t('none configured')] : [benchedSub]);
    // REQ: OBS-041 (ADR-227) — exact count, "about N" past a dozen, "N or more" from `orMore` /
    // `clientsOrMore` (never applying range-wide `saturated` to an exact recent `active` slot),
    // or "–" with the note when unavailable or stale.
    const ct = clientsTile(sig.clients, verdictFull?.series);
    const clients = mk('clients', 'mon-cli', label.cli, null, ct.value, ct.subs, true);
    return [resolution, latency, nodes, upstreams, clients];
  });
  /** Scrolls to the evidence of a tile; a tile whose chart is folded away opens the fold first. */
  async function jump(c: Cell) {
    if (c.fold && !moreOpen) {
      moreOpen = true;
      await tick();
    }
    // A chart that is not drawn (no answers recorded; the range still loading) leaves the tile going to the section's top.
    const target = document.getElementById(c.id) ?? document.getElementById('mon-resolution');
    target?.scrollIntoView({ behavior: window.matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth', block: 'start' });
  }

  // ---- The verdict
  const level = $derived(status?.level ?? 'unknown');
  const maintenance = $derived(status?.maintenance ?? []);
  const missing = $derived(common?.missingNodes ?? []);
  const asOf = $derived(common ? clock(common.generatedUnixSeconds) : '');
  const announce = $derived(store.announced ? t('Service health: {level}. {headline}', { level: levelText(store.announced.level), headline: say(store.announced.headline, 'status').text }) : '');
  const failedRead = $derived(
    store.error instanceof UnreadableAnswer
      ? new Error(t("The server's answer isn't a Service health overview"))
      : store.error instanceof TimedOut
        ? new Error(t("The server didn't answer within 30 s"))
        : store.error,
  );

  // ---- The evidence over the range
  const times = $derived(full?.times ?? []);
  const step = $derived(full?.stepSeconds ?? 60);
  const from = $derived(full ? firstBucket(times, step, full.collectingSinceUnixSeconds) : 0);
  const tt = $derived(times.slice(from));
  const cut = (v: readonly (number | null)[] | undefined) => padNull(v, times.length).slice(from);
  const cutBool = (v: readonly boolean[] | undefined) => padBool(v, times.length).slice(from);
  const series = $derived(full?.series ?? null);
  const unavailable = $derived(!!full && !hasData(series?.answers));
  const nodeRows = $derived(full?.nodes ?? []);
  const oneNode = $derived(nodeRows.length <= 1);
  const nodePlan = $derived(
    planSeries(
      nodeRows.map((n) => ({ id: n.id, label: n.name, values: cut(n.qps), site: n.role === 'resolver' ? n.site : undefined, named: true })),
      tt.length,
      { other: t('Other nodes'), pods: (site) => t('Resolver pods ({site})', { site }) },
    ),
  );
  const nodeSeries = $derived<RawSeries[]>(nodePlan.series.map((s) => ({ key: s.key, label: s.label, color: s.color, values: s.values, named: s.named })));
  const totalQps = $derived(sumSeries(nodePlan.series.map((s) => s.values), tt.length));
  const answersCut = $derived(cut(series?.answers));
  const causeWord: Record<string, string> = { upstream: t('SERVFAIL from an upstream'), resolver: t('SERVFAIL from this resolver'), other: t('SERVFAIL (cache or not split)') };
  const causeColor: Record<string, string> = { upstream: '--s-blocked', resolver: '--s-local', other: '--s-other' };
  const failSeries = $derived<RawSeries[]>([
    ...(series?.servfailCauses ?? [])
      .filter((c) => hasSome(c.counts))
      .map((c) => ({ key: `cause:${c.cause}`, label: own(causeWord, c.cause) ?? c.cause, color: own(causeColor, c.cause) ?? '--s-other', values: cut(c.counts), den: answersCut })),
    { key: 'stale', label: t('Served stale'), color: '--mk-note', values: cut(series?.stale), den: answersCut },
  ]);
  // A floor of 1% on the axis: noise around 0.03% must not look like an incident.
  const failMax = $derived(Math.max(1, ...failSeries.map((s) => Math.max(0, ...shareSeries(s.values, answersCut).map((v) => (v ?? 0) * 1.15)))));
  const latSeries = $derived<RawSeries[]>([
    { key: 'p50', label: t('p50'), color: '--seq-1', values: cut(series?.p50Ms) },
    { key: 'p95', label: t('p95'), color: '--seq-2', values: cut(series?.p95Ms) },
    { key: 'p99', label: t('p99'), color: '--seq-3', values: cut(series?.p99Ms) },
  ]);
  const rangeClients = $derived(full?.signals.clients ?? sig?.clients ?? null);
  const clientsOn = $derived(!!rangeClients?.available);
  const clientsWindowS = $derived(rangeClients?.windowSeconds || (step >= 3600 ? 3600 : 300));
  const clientsValues = $derived(cut(series?.clients));
  const clientsOrMoreCut = $derived(cutBool(series?.clientsOrMore));
  // REQ: OBS-041 (ADR-227) — distinct clients series with per-bucket `orMore` flags for lower bounds.
  const clientSeries = $derived<RawSeries[]>([
    { key: 'clients', label: t('Active clients'), color: '--s-forwarded', values: clientsValues, orMore: clientsOrMoreCut },
  ]);
  const clientNote = $derived(rangeClients?.note ? say(rangeClients.note, 'note') : null);
  const spokenClients = $derived.by(() => {
    const x = nowAndPeakClients(clientsValues, clientsOrMoreCut, tt);
    return x
      ? t('Now {now}; highest {peak} at {at}.', {
          now: clientCount(x.now, x.nowOrMore),
          peak: clientCount(x.peak, x.peakOrMore),
          at: when(x.at),
        })
      : t('No data yet.');
  });

  /** Screen readers get each chart in one sentence: now, and the peak with its time. */
  const spoken = (values: readonly (number | null)[], f: (n: number) => string): string => {
    const x = nowAndPeak(values, tt);
    return x ? t('Now {now}; highest {peak} at {at}.', { now: f(x.now), peak: f(x.peak), at: when(x.at) }) : t('No data yet.');
  };

  // ---- Upstreams
  const upRows = $derived(full?.upstreams ?? []);
  const upPlan = $derived(
    planSeries(
      upRows.filter((u) => hasData(u.answers)).map((u) => ({ id: upstreamKey(u), label: u.folded ? t('Quietest upstreams, summed') : u.name, values: cut(u.answers), named: !u.folded })),
      tt.length,
      { other: t('Other upstreams'), pods: (site) => site },
    ),
  );
  const upSeries = $derived<RawSeries[]>(upPlan.series.map((s) => ({ key: s.key, label: s.label, color: s.color, values: s.values, named: s.named })));
  const tableOnly = $derived(upRows.filter((u) => u.answers === undefined).length);
  const transportWord = (x: string) => own(TRANSPORT, x) ?? x;

  // ---- Nodes
  const thisName = $derived(nodeRows.find((n) => n.thisNode)?.name ?? null);
  const reasonOf = (name: string) => (answer?.common.missingNodes ?? []).find((m) => m.node === name)?.reason;
  const histNote = (n: (typeof nodeRows)[number]): Said | null => {
    if (n.history === 'ok' || n.history === 'none') return null;
    if (n.history === 'older_version') return { text: t('Older version: no history'), en: false };
    if (n.history === 'missing') {
      const why = reasonOf(n.name);
      return { text: why ? t('History missing ({why})', { why: missingWord(why) }) : t('History missing'), en: false };
    }
    if (n.history === 'unavailable' && n.historyNote) {
      const s = say(n.historyNote, 'note');
      return { text: t('History unavailable: {sentence}', { sentence: s.text }), en: s.en };
    }
    return null;
  };

  // ---- What changed
  let showAll = $state(false);
  const eventKeys = $derived(keyed(events, (e) => `${e.tMs}|${e.kind}|${e.node ?? ''}`));
  const shownEvents = $derived(showAll ? eventKeys : eventKeys.slice(0, 7));
  const checkKeys = $derived(keyed(full?.checks ?? [], (c) => c.key));

  // Phones: shorter charts, and the two charts that matter least behind "More charts".
  const phone = window.matchMedia('(max-width: 560px)');
  let narrow = $state(phone.matches);
  let moreOpen = $state(!phone.matches);
  $effect(() => {
    const on = () => {
      narrow = phone.matches;
      moreOpen = !phone.matches;
    };
    phone.addEventListener('change', on);
    return () => phone.removeEventListener('change', on);
  });
  const chartH = $derived(narrow ? 118 : 150);
  const pts = $derived(tt.length);
</script>

{#snippet sentence(x: Said)}<span lang={lang(x)}>{x.text}</span>{/snippet}
{#snippet look(href: string, what: string)}<a class="small look" {href} aria-label={t('Look: {what}', { what })}>{t('Look')}</a>{/snippet}

{#snippet changes()}
  {#if events.length === 0}
    <p class="empty small">{t('No changes in this range.')}</p>
  {:else}
    <ol class="events" data-testid="mon-events">
      {#each shownEvents as k (k.key)}
        {@const e = k.item}
        {@const said = say(e, 'event')}
        {@const link = appLink(e.href)}
        <li>
          <time class="muted small" datetime={new Date(e.tMs).toISOString()}>{when(e.tMs / 1000)}</time>
          <StatusGlyph level={levelTone(e.level)} size={14} />
          <span class="et">{@render sentence(said)}{#if e.node}<span class="muted small"><span class="sep" aria-hidden="true">·</span><span translate="no">{e.node}</span></span>{/if}</span>
          {#if link}{@render look(link, said.text)}{/if}
        </li>
      {/each}
    </ol>
    {#if events.length > 7}
      <button class="link small more-events" aria-expanded={showAll} onclick={() => (showAll = !showAll)}>{showAll ? t('Show fewer') : t('Show {n} more', { n: events.length - 7 })}</button>
    {/if}
  {/if}
{/snippet}

<div class="page mon" data-testid="service-health">
  <div class="page-head">
    <h1>{t('Service health')}<HelpButton id="service-health" /></h1>
    <div class="ctl">
      {#if common}
        <span class="asof muted small" class:stale={store.stale} data-testid="mon-asof">
          {#if store.stale}{t('Stale since {time} · refreshes every 30 s', { time: asOf })}{:else}{t('As of {time} · refreshes every 30 s', { time: asOf })}{/if}
        </span>
      {/if}
      <div class="seg" role="group" aria-label={t('Time range')}>
        {#each RANGES as r (r)}
          <button aria-pressed={range === r} onclick={() => go(r)}>{rangeWord[r]}</button>
        {/each}
      </div>
    </div>
  </div>
  <!-- Said only when the level changes between two answers (never for the first). -->
  <p class="sr-only" role="status" aria-live="polite" data-testid="mon-live">{announce}</p>

  {#if firstLoad && store.error}
    <div data-testid="mon-error"><ErrorNote error={failedRead} /></div>
  {/if}

  <!-- 1. The verdict: one level, one sentence, then at most two lines of detail. -->
  <section class="banner" data-testid="mon-status" data-level={level} aria-labelledby="mon-status-h">
    <StatusGlyph level={firstLoad ? 'unknown' : levelTone(level)} size={30} />
    <div class="btext">
      <h2 class="bh" id="mon-status-h">
        {#if status}
          <strong>{levelText(level)}</strong><span class="dot-sep" aria-hidden="true"></span>{@render sentence(say(status.headline, 'status'))}
        {:else if store.error}
          <strong>{t('Unknown')}</strong><span class="dot-sep" aria-hidden="true"></span>{t("The overview can't be read right now")}
        {:else}
          <strong>{t('Checking…')}</strong>
        {/if}
      </h2>
      {#if status}
        {#if store.stale}
          <p class="bd" data-testid="mon-stale"><StatusGlyph level="info" size={14} /><span>{t('Not refreshed since {time}', { time: asOf })}</span></p>
        {/if}
        {#each keyed(status.detail ?? [], (d) => d.code) as d (d.key)}<p class="bd">{@render sentence(say(d.item, 'status'))}</p>{/each}
        {#if status.earlier}
          <p class="bi" data-testid="mon-earlier">
            <StatusGlyph level={levelTone(status.earlier.level)} size={14} /><span><strong>{t('Earlier:')}</strong> {@render sentence(say(status.earlier.text, 'status'))}</span>
          </p>
        {/if}
        {#each keyed(maintenance, (m) => `${m.node ?? ''}|${m.until}`) as m (m.key)}
          <p class="bd" data-testid="mon-maintenance">
            <StatusGlyph level="info" size={14} />
            <span>{t('{n} node in maintenance until {time} ({reason})', { n: 1, time: endsAt(m.item.until), reason: m.item.reason })}{#if m.item.node}<span><span class="sep" aria-hidden="true">·</span><span translate="no">{m.item.node}</span></span>{/if}</span>
          </p>
        {/each}
        {#if common?.collectingSinceUnixSeconds}
          <p class="bd" data-testid="mon-collecting">{t('Collecting since {time}: the charts fill in as data arrives.', { time: when(common.collectingSinceUnixSeconds) })}</p>
        {/if}
      {/if}
    </div>
  </section>

  <!-- 2. Five signals; each jumps to its evidence. -->
  <div class="signals" data-testid="mon-signals">
    {#each cells as c (c.key)}
      <button type="button" class="sig" data-testid={`mon-signal-${c.key}`} data-level={c.level ?? undefined} onclick={() => void jump(c)} aria-label={c.aria}>
        <span class="sl">{#if c.level}<StatusGlyph level={levelTone(c.level)} size={14} />{/if}{c.label}</span>
        <span class="sv" class:bad={c.level === 'severe'} class:warn={c.level === 'degraded'}>{c.value}</span>
        {#each c.subs as sub, i (i)}<span class="ss" lang={lang(sub)}>{sub.text}</span>{/each}
      </button>
    {/each}
  </div>

  {#if missing.length}
    <div class="notice warn small" data-testid="mon-partial">
      {t("Partial results: {nodes} didn't answer the cluster read, so the charts leave out their numbers. Their DNS state below comes from heartbeats.", { nodes: missing.map((m) => m.node).join(', ') })}
    </div>
  {/if}

  {#if !answer}
    {#if rangeFailed}
      <!-- The verdict above is the newest answer held: only this range's evidence could not be read. -->
      <div data-testid="mon-range-error"><ErrorNote error={failedRead} /></div>
    {:else}
      <!-- Nothing yet: the charts' room is kept, so nothing moves when the answer arrives. -->
      <div class="charts" aria-hidden="true"><div class="card chart wait"></div><div class="card chart wait"></div></div>
    {/if}
  {:else if answer && !full}
    <div class="notice small" data-testid="mon-summary-only">{t("Only a summary was returned: the charts and tables aren't available.")}</div>
    <section class="sec" aria-labelledby="mon-ev-h">
      <div class="sh"><h2 id="mon-ev-h">{t('What changed')}</h2></div>
      {@render changes()}
    </section>
  {:else if full}
    <!-- 3. Resolution over time. -->
    <section class="sec" id="mon-resolution" aria-labelledby="mon-res-h">
      <div class="sh">
        <h2 id="mon-res-h">{t('Resolution')} <span class="muted small">{t('every node together')}</span></h2>
        <a class="small" href="#/">{t('Dashboard')}</a>
      </div>
      {#if unavailable}
        <div class="unavail" data-testid="mon-unavailable">
          <StatusGlyph level="unknown" size={18} />
          <span
            >{#each (status?.reasons ?? []).filter((r) => r.code === 'history_unavailable').slice(0, 1) as r (r.code)}{@render sentence(say(reasonAsCoded(r), 'status'))}{:else}{t('No answers are recorded for this range yet.')}{/each}</span
          >
        </div>
      {:else}
        <div class="charts">
          <div class="card chart" data-testid="mon-chart-answers">
            <h3>{t('Answers per second')} {#if !oneNode}<span class="muted">{t('by node')}</span>{/if}</h3>
            <p class="sr-only">{spoken(totalQps, rate)}</p>
            <SmoothChart title={oneNode ? t('Answers per second') : t('Answers per second by node')} times={tt} series={nodeSeries} mode="stack" height={chartH} maxPoints={pts} legendValue="last" format={rate} axes="minimal" sync="mon" {markers} />
          </div>
          <div class="card chart" data-testid="mon-chart-failed">
            <h3>{t('Failed answers')} <span class="muted">{t('share of all answers')}</span></h3>
            <p class="sr-only">{spoken(shareSeries(cut(series?.servfail), answersCut), (v) => pct(v, 2))}</p>
            <SmoothChart title={t('Failed answers')} times={tt} series={failSeries} mode="line" height={chartH} maxPoints={pts} yMax={failMax} legendValue="last" axes="minimal" sync="mon" {markers} />
          </div>
          <details class="more" bind:open={moreOpen}>
            <summary>{t('More charts: Latency, Active clients')}</summary>
            <div class="charts inner">
              <div class="card chart" id="mon-lat" data-testid="mon-chart-latency">
                <h3>{t('Latency')} <span class="muted">{t('estimates, in ms')}</span></h3>
                <p class="sr-only">{spoken(cut(series?.p95Ms), estimate)}</p>
                <SmoothChart title={t('Latency percentiles')} times={tt} series={latSeries} mode="line" height={chartH} maxPoints={pts} legendValue="last" format={estimate} axisFormat={short} axes="minimal" sync="mon" />
              </div>
              <div class="card chart" class:compact={!clientsOn} id="mon-cli" data-testid="mon-chart-clients">
                <h3>
                  {t('Active clients')}
                  {#if clientsOn}<span class="muted">{clientsWindowS >= 3600 ? t('distinct devices per hour · estimates') : t('distinct devices per 5 min · estimates')}</span>{/if}
                </h3>
                {#if clientsOn}
                  <p class="sr-only">{spokenClients}</p>
                  <SmoothChart title={t('Active clients')} times={tt} series={clientSeries} mode="area" height={chartH} maxPoints={pts} legend={false} legendValue="none" format={clientCount} axisFormat={short} axes="minimal" sync="mon" />
                  {#if clientNote}
                    <p class="muted small clients-note" data-testid="mon-clients-note">{@render sentence(clientNote)}</p>
                  {/if}
                {:else if clientNote}
                  <p class="muted small clients-note" data-testid="mon-clients-note">{@render sentence(clientNote)}</p>
                {/if}
              </div>
            </div>
          </details>
        </div>
      {/if}
    </section>

    <!-- 4. Nodes: what each one says about itself, and whose observation it is. -->
    <section class="sec" id="mon-nodes" aria-labelledby="mon-nodes-h" data-testid="mon-nodes">
      <div class="sh">
        <h2 id="mon-nodes-h">{t('Nodes')}<HelpButton id="health-nodes" /></h2>
        <a class="small" href="#/cluster">{t('Cluster')}</a>
      </div>
      {#if nodeRows.length}
        <ul class="rows nodes" aria-label={t('Nodes')}>
          <li class="row head" aria-hidden="true">
            <span>{t('Node')}</span><span>{t('State')}</span><span class="num">{t('Now')}</span><span class="num">{t('Lag')}</span><span class="ver">{t('Version')}</span>
          </li>
          {#each keyed(nodeRows, (n) => n.id) as k (k.key)}
            {@const n = k.item}
            {@const hist = histNote(n)}
            <li class="row" data-testid={`mon-node-${n.name}`} data-state={n.state}>
              <span class="who">
                <i class="dot" class:none={!nodePlan.colorOf[n.id]} style:background={nodePlan.colorOf[n.id] ? `var(${nodePlan.colorOf[n.id]})` : undefined}></i><strong translate="no">{n.name}</strong>
                <span class="chip" class:primary={n.role === 'primary'}>{roleWord(n.role)}</span>
                {#if n.thisNode}<span class="chip">{t('this node')}</span>{/if}
              </span>
              <span class="st" title={stateHint(n.state)}>
                <StatusGlyph level={stateTone(n.state)} size={15} />
                <span>{stateWord(n.state)}</span>
                {#if n.state === 'not_answering' && (n.ready === false || n.probeFailing)}
                  <span class="muted small">({[n.ready === false ? t('not ready') : '', n.probeFailing ? t('a listener check fails') : ''].filter(Boolean).join(', ')})</span>
                {/if}
              </span>
              <span class="num"><span class="mlabel">{t('Now')} </span>{n.qpsNow == null ? '–' : t('{n}/s', { n: rate(n.qpsNow) })}</span>
              <span class="num"><span class="mlabel">{t('Lag')} </span>{n.role === 'primary' ? '—' : n.lagSeconds == null ? '–' : duration(n.lagSeconds)}</span>
              <span class="ver muted small"><span class="mlabel">{t('Version')} </span><span class="vn" translate="no">{n.version}</span></span>
              <span class="notes muted small">
                {#if n.versionDiffers}<span>{t('differs from the primary')}</span>{/if}
                {#if n.observer && n.observer !== thisName}<span>{t('heard by {observer}', { observer: n.observer })}</span>{/if}
                {#if n.seenAgoSeconds}<span>{t('heard {age} ago', { age: duration(n.seenAgoSeconds) })}</span>{/if}
                {#if hist}<span class="warn-text" data-testid="mon-node-history">{@render sentence(hist)}</span>{/if}
                {#if (n.restartsUnclean1h ?? 0) > 0}<span class="warn-text">{tn('{n} unclean restart in the last hour', '{n} unclean restarts in the last hour', n.restartsUnclean1h ?? 0, { n: n.restartsUnclean1h ?? 0 })}</span>{/if}
                {#if n.syncError}<span class="warn-text">{@render sentence(say(n.syncError, 'note'))}</span>{/if}
              </span>
              {#if n.runs?.length}
                <span class="strip-cell"><StateStrip runs={n.runs} from={full.fromUnixSeconds} to={full.toUnixSeconds} name={n.name} /></span>
              {/if}
            </li>
          {/each}
          {#if nodeRows.some((x) => x.runs?.length)}
            <li class="axis-row" aria-hidden="true"><StripAxis from={full.fromUnixSeconds} to={full.toUnixSeconds} /></li>
          {/if}
        </ul>
        {#if (full.nodesOmitted ?? 0) > 0}
          <p class="muted small">{tn('{n} more node not shown', '{n} more nodes not shown', full.nodesOmitted ?? 0, { n: full.nodesOmitted ?? 0 })}</p>
        {/if}
      {:else}
        <p class="empty small">{t('No node rows in this answer.')}</p>
      {/if}
    </section>

    <!-- 5. Upstreams: who served the cache misses. -->
    <section class="sec" id="mon-upstreams" aria-labelledby="mon-ups-h" data-testid="mon-upstreams">
      <div class="sh">
        <h2 id="mon-ups-h">{t('Upstreams')} <span class="muted small">{t('who served the cache misses')}</span></h2>
        <a class="small" href="#/upstreams">{t('Upstreams')}</a>
      </div>
      {#if !unavailable && upSeries.length}
        <div class="card chart" data-testid="mon-chart-upstreams">
          <h3>{t('Answers per second')} <span class="muted">{t('by upstream')}</span></h3>
          <SmoothChart title={t('Answers per second by upstream')} times={tt} series={upSeries} mode="stack" height={150} maxPoints={pts} legendValue="last" format={rate} axes="minimal" sync="mon" {markers} />
        </div>
      {/if}
      {#if tableOnly > 0}
        <p class="muted small" data-testid="mon-up-note">{tn('Per-bucket lines are drawn for the busiest upstreams of each node; {n} is in the table only', 'Per-bucket lines are drawn for the busiest upstreams of each node; {n} are in the table only', tableOnly, { n: tableOnly })}</p>
      {/if}
      {#if upRows.length}
        <ul class="rows ups" aria-label={t('Upstreams')}>
          <li class="row head" aria-hidden="true">
            <span>{t('Upstream')}</span><span class="num">{t('Share')}</span><span class="num">{t('Success')}</span><span class="num">{t('p95')}</span>
          </li>
          {#each keyed(upRows, upstreamKey) as k (k.key)}
            {@const u = k.item}
            {@const color = upPlan.colorOf[upstreamKey(u)]}
            <li class="row" data-testid={`mon-up-${upstreamKey(u)}`}>
              <span class="who">
                <i class="dot" class:none={!color} style:background={color ? `var(${color})` : undefined}></i>
                {#if u.folded}<strong>{t('Quietest upstreams, summed')}</strong>{:else}<strong translate="no">{u.name}</strong>{/if}
                <span class="muted small" translate="no">{transportWord(u.transport)}</span>
                {#if u.breaker !== 'closed'}<BreakerBadge value={u.breaker} />{/if}
                {#if !u.configured && !u.folded}<span class="muted small">{t('no longer configured')}</span>{/if}
                {#if u.benchedOn?.length}<span class="note warn-text small">{t('benched on {nodes}', { nodes: u.benchedOn.join(', ') })}</span>{/if}
              </span>
              <span class="num"><span class="mlabel">{t('Share')} </span>{pct(u.sharePct, 0)}</span>
              <span class="num"><span class="mlabel">{t('Success')} </span>{u.successPct == null ? '–' : pct(u.successPct, u.successPct >= 99.95 || u.successPct === 0 ? 0 : 1)}</span>
              <span class="num"><span class="mlabel">{t('p95')} </span>{estimate(u.p95Ms)}</span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="empty small">{t('No upstream answered in this range.')}</p>
      {/if}
    </section>

    <!-- 6. What changed, and the slower-moving checks. -->
    <div class="pair">
      <section class="sec" aria-labelledby="mon-ev-h">
        <div class="sh">
          <h2 id="mon-ev-h">{t('What changed')} <span class="muted small">{t('last {range}', { range: rangeWord[range] })}</span></h2>
        </div>
        {@render changes()}
      </section>
      <section class="sec" aria-labelledby="mon-ch-h" data-testid="mon-checks">
        <div class="sh"><h2 id="mon-ch-h">{t('Supporting checks')}</h2></div>
        {#if checkKeys.length === 0}
          <p class="empty small">{t('No supporting checks in this answer.')}</p>
        {:else}
          <ul class="checks">
            {#each checkKeys as k (k.key)}
              {@const c = k.item}
              {@const said = say(c.value, 'check')}
              {@const link = appLink(c.href)}
              <li data-testid={`mon-check-${c.key}`}>
                <StatusGlyph level={levelTone(c.level)} size={15} />
                <strong>{checkWord(c.key)}</strong>
                <span class="cv muted">{@render sentence(said)}</span>
                {#if link}{@render look(link, `${checkWord(c.key)}: ${said.text}`)}{/if}
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    </div>
  {/if}
</div>

<style>
  .mon {
    gap: 22px;
  }
  .ctl {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 14px;
  }
  .asof.stale {
    color: var(--warn-strong);
    font-weight: 600;
  }

  /* The verdict. Calm when healthy: a hairline accent, no fill. */
  .banner {
    display: flex;
    gap: 14px;
    align-items: flex-start;
    padding: 14px 18px;
    border-radius: var(--radius);
    background: var(--surface);
    border: 1px solid var(--card-border);
    border-inline-start: 4px solid var(--ok);
    box-shadow: var(--shadow);
  }
  .banner[data-level='degraded'] {
    border-inline-start-color: var(--warn);
    background: color-mix(in srgb, var(--warn) 7%, var(--surface));
  }
  .banner[data-level='severe'] {
    border-inline-start-color: var(--bad);
    background: color-mix(in srgb, var(--bad) 8%, var(--surface));
  }
  .banner[data-level='unknown'] {
    border-inline-start-color: var(--muted);
  }
  .btext {
    display: grid;
    gap: 3px;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .btext p,
  .btext h2 {
    margin: 0;
  }
  .bh {
    font-size: 16px;
    font-weight: 400;
    line-height: 1.35;
  }
  .bh strong {
    font-weight: 650;
  }
  .dot-sep::before {
    content: '·';
    margin: 0 8px;
    color: var(--muted);
  }
  .bd {
    display: flex;
    gap: 6px;
    align-items: center;
    color: var(--muted);
  }
  .bd > span,
  .bi > span {
    min-width: 0;
  }
  .bi {
    display: flex;
    gap: 6px;
    align-items: center;
    margin-top: 4px !important;
    color: var(--text);
  }

  /* The five signals: plain numbers between hairlines, like the dashboard's. */
  .signals {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px 12px;
  }
  .sig {
    display: grid;
    gap: 1px;
    justify-items: start;
    align-content: start;
    text-align: start;
    min-height: 62px;
    padding: 2px 0;
    border: 0;
    border-radius: 6px;
    background: none;
    min-width: 0;
  }
  .sig:hover {
    background: none;
  }
  .sig:hover .sv {
    text-decoration: underline;
    text-decoration-thickness: 1px;
    text-underline-offset: 4px;
  }
  .sl {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
    color: var(--muted);
    white-space: nowrap;
  }
  .sv {
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    font-size: 24px;
    font-weight: 650;
    letter-spacing: -0.02em;
    font-variant-numeric: tabular-nums;
    line-height: 1.2;
    white-space: nowrap;
  }
  .sv.bad {
    color: var(--bad-strong);
  }
  .sv.warn {
    color: var(--warn-strong);
  }
  .ss {
    font-size: 12px;
    color: var(--muted);
    max-width: 100%;
    overflow-wrap: anywhere;
  }
  .sep {
    margin-inline: 0.45em;
  }

  /* Sections: a heading over a hairline (the dashboard's plain sections). */
  .sec {
    min-width: 0;
  }
  .sh {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    justify-content: space-between;
    gap: 6px 10px;
    margin: 0 0 12px;
    padding: 0 0 8px;
    border-bottom: 1px solid var(--border);
  }
  .sh h2 {
    margin: 0;
    font-size: 14px;
  }
  .charts {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 14px;
  }
  .chart {
    padding: 12px 14px 6px;
    min-height: 120px;
  }
  .chart h3 {
    margin: 0 0 4px;
    font-size: 13px;
    font-weight: 600;
  }
  .chart h3 .muted {
    font-weight: 400;
    font-size: 12px;
  }
  .chart.wait {
    min-height: 230px;
  }
  /* A signal that is not recorded: a heading and one line, not a chart's room. */
  .chart.compact {
    min-height: 0;
    align-self: start;
    padding-block-end: 10px;
  }
  .clients-note {
    margin: 8px 0 0;
  }
  .more {
    grid-column: 1 / -1;
    min-width: 0;
  }
  .more > summary {
    display: none;
    cursor: pointer;
    padding: 6px 0;
    color: var(--link);
  }
  .more > summary::before {
    content: '';
    display: inline-block;
    inline-size: 7px;
    block-size: 7px;
    margin-inline-end: 10px;
    border-inline-end: 2px solid currentcolor;
    border-block-end: 2px solid currentcolor;
    transform: translateY(-2px) rotate(-45deg);
    transition: transform 0.15s;
  }
  .more[open] > summary::before {
    transform: translateY(-2px) rotate(45deg);
  }
  .more > summary:dir(rtl)::before {
    transform: translateY(-2px) rotate(45deg);
  }
  .more[open] > summary:dir(rtl)::before {
    transform: translateY(-2px) rotate(-45deg);
  }
  .more .inner {
    margin-top: 0;
  }
  .unavail {
    display: flex;
    gap: 10px;
    align-items: center;
    padding: 18px;
    border-radius: var(--radius);
    background: repeating-linear-gradient(135deg, var(--surface-2) 0 6px, transparent 6px 12px);
    border: 1px dashed var(--border);
    color: var(--text);
  }

  /* Rows: a name, its state, then figures. A grid, so the columns line up from row to row. */
  .rows {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .row {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 6px 14px;
    align-items: center;
    padding: 9px 0;
    border-bottom: 1px solid var(--surface-2);
  }
  .row.head {
    display: none;
  }
  .who {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 8px;
    min-width: 0;
  }
  .who strong,
  .notes span {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .st {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 6px;
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex: none;
  }
  .dot.none {
    border: 1px solid var(--muted);
  }
  .chip {
    padding: 0 7px;
    border: 1px solid var(--border);
    border-radius: 999px;
    font-size: 11.5px;
    color: var(--muted);
    white-space: nowrap;
  }
  .chip.primary {
    border-color: var(--accent);
    color: var(--accent-strong);
  }
  .note {
    flex-basis: 100%;
    padding-inline-start: 16px;
  }
  .notes {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 14px;
    grid-column: 1 / -1;
  }
  .notes:empty {
    display: none;
  }
  .warn-text {
    color: var(--warn-strong);
  }
  .num {
    position: relative;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .mlabel {
    margin-inline-end: 4px;
    color: var(--muted);
    font-size: 12px;
  }
  .ver {
    position: relative;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .strip-cell {
    grid-column: 1 / -1;
  }
  .axis-row {
    padding: 0 0 4px;
  }
  #mon-upstreams .chart {
    margin-bottom: 8px;
  }

  .pair {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 22px 36px;
  }

  /* What changed / checks: one line each. */
  .events,
  .checks {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
  }
  .events li,
  .checks li {
    display: flex;
    gap: 10px;
    align-items: baseline;
    padding: 7px 0;
    border-bottom: 1px solid var(--surface-2);
  }
  .events li:last-child,
  .checks li:last-child {
    border-bottom: 0;
  }
  .events li :global(.glyph),
  .checks li :global(.glyph) {
    align-self: center;
  }
  .events time {
    flex: none;
    min-inline-size: 76px;
    font-variant-numeric: tabular-nums;
  }
  .et,
  .cv {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .checks li {
    display: grid;
    grid-template-columns: auto minmax(104px, 11rem) minmax(0, 1fr) auto;
  }
  .checks strong {
    min-width: 0;
    overflow-wrap: anywhere;
    font-weight: 600;
  }
  .look {
    flex: none;
  }
  .more-events {
    margin-top: 6px;
  }

  /* Tablet and up: two charts a row, rows as a grid. */
  @media (min-width: 561px) {
    .signals {
      grid-template-columns: repeat(3, minmax(0, 1fr));
    }
    .charts {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }
    .charts.inner {
      grid-column: 1 / -1;
    }
    .nodes .row {
      grid-template-columns: minmax(170px, 1.4fr) minmax(140px, 1.2fr) minmax(84px, max-content) minmax(64px, max-content);
    }
    .ups .row {
      grid-template-columns: minmax(200px, 1fr) minmax(56px, max-content) minmax(64px, max-content) minmax(80px, max-content);
    }
    .row.head {
      display: grid;
      padding: 0 0 4px;
      font-size: 11.5px;
      font-weight: 600;
      letter-spacing: 0.04em;
      text-transform: uppercase;
      color: var(--muted);
      border-bottom: 1px solid var(--surface-2);
    }
    .num {
      text-align: end;
    }
    /* The column heads say what a figure is, so the words are not drawn here; a screen reader still hears them. */
    .mlabel {
      position: absolute;
      inline-size: 1px;
      block-size: 1px;
      margin: 0;
      overflow: hidden;
      clip-path: inset(50%);
      white-space: nowrap;
    }
    .ver {
      display: none;
    }
  }
  @media (min-width: 1101px) {
    .signals {
      grid-template-columns: repeat(5, minmax(0, 1fr));
      gap: 0;
    }
    .sig {
      padding: 2px 18px;
      border-inline-start: 1px solid var(--border);
      border-radius: 0;
    }
    .sig:first-child {
      padding-inline-start: 0;
      border-inline-start: 0;
    }
    .nodes .row {
      grid-template-columns: minmax(200px, 1.4fr) minmax(160px, 1.2fr) minmax(84px, max-content) minmax(64px, max-content) minmax(130px, 11rem);
    }
    .ver {
      display: block;
      text-align: end;
    }
    .pair {
      grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
    }
  }
  /* Phones: one column, the rows as stacked blocks ("Now 11/s · Lag 0 s"), the two lesser charts folded. */
  @media (max-width: 560px) {
    .row {
      grid-template-columns: repeat(2, auto) minmax(0, 1fr);
    }
    .row .who,
    .row .st,
    .row .strip-cell {
      grid-column: 1 / -1;
    }
    .row .ver {
      display: none;
    }
    .banner {
      padding: 12px 14px;
      gap: 10px;
    }
    .bh {
      font-size: 15px;
    }
    .sv {
      font-size: 21px;
    }
    .more > summary {
      display: block;
    }
    .events time {
      min-inline-size: 66px;
    }
    .checks li {
      grid-template-columns: auto minmax(0, 1fr) auto;
      grid-template-areas: 'g l a' 'g v a';
      row-gap: 0;
    }
    .checks li :global(.glyph) {
      grid-area: g;
      align-self: start;
      margin-top: 2px;
    }
    .checks strong {
      grid-area: l;
    }
    .checks .cv {
      grid-area: v;
    }
    .checks .look {
      grid-area: a;
    }
  }
</style>
