<script lang="ts">
  // REQ: API-005, OBS-007 — the query log: filters (kept in the URL), newest first, paging by
  // cursor, a stage-timing bar per row, and "Why?" (explain, FLT-013) in a drawer.
  import { api, type S } from '../lib/api';
  import { route, navigate } from '../lib/router.svelte';
  import { logDate, logDateTimeTz, logDayKey, logDayLabel, logTime, ms, num } from '../lib/format';
  import { browserTz, displayTz, ianaTimeZones, setDisplayTz } from '../lib/tz.svelte';
  import Drawer from '../lib/components/Drawer.svelte';
  import ErrorNote from '../lib/components/ErrorNote.svelte';
  import ExplainView from '../lib/components/ExplainView.svelte';
  import StatusBadge from '../lib/components/StatusBadge.svelte';
  import ClientChip from '../lib/components/ClientChip.svelte';
  import HelpButton from '../lib/components/HelpButton.svelte';
  import QuickRuleForm from '../lib/components/QuickRuleForm.svelte';
  import CacheCard from '../lib/components/CacheCard.svelte';
  import SortTh from '../lib/components/SortTh.svelte';
  import { sortBy, toggleSort, type SortState } from '../lib/sort';
  import { can } from '../lib/session.svelte';
  import { mayBeAt } from '../lib/deviceKeys';
  import { relabelRows } from '../lib/queryRows';
  import DomainIcon from '../lib/icons/DomainIcon.svelte';
  import { tr } from '../lib/i18n';
  import T from '../lib/i18n/T.svelte';
  const { t } = tr('queries');

  // The statuses are the server's words: the chips show them as the log's own badges do, and the
  // value that goes in the URL is the same word.
  const STATUSES = ['blocked', 'cached', 'refreshed', 'forwarded', 'local', 'stale', 'special', 'refused', 'servfail', 'rate_limited'];
  const RANGES = [
    { v: '-15m', l: t('15 min') },
    { v: '-1h', l: t('1 h') },
    { v: '-24h', l: t('24 h') },
    { v: '-168h', l: t('7 days') },
    { v: '', l: t('All') },
  ];
  // The live badge's words and the constant texts of every row, read once for the page's life.
  const liveText = { open: t('streaming'), connecting: t('connecting'), retrying: t('retrying') };
  const nodeTip = t('The cluster node that answered');
  const upstreamTip = t('The upstream whose answer was used');
  // REQ: FLT-005, FLT-013 (ADR-245, GitHub issue #151) — name tells operators both actions behind it.
  const whyText = t('Explain & rule');
  const allowText = t('Allow');
  const allowingText = t('Allowing…');
  const allowedText = t('Allowed');
  const localTz = browserTz();
  const tzZones = ianaTimeZones();
  const PAGE = 100;

  // The form mirrors the URL; "Search" writes it, and the URL drives loading.
  let name = $state('');
  // REQ: OBS-003 (ADR-171) — `match` holds the Match select's value: a match, or `!` and a match
  // for "does not ..." (the URL keeps them apart: `match=substring&nameNot=true`).
  let match = $state('substring');
  let client = $state('');
  let statuses = $state(new Set<string>());
  let qtype = $state('');
  let rcode = $state('');
  let clientNot = $state(false);
  let statusNot = $state(false);
  let qtypeNot = $state(false);
  let rcodeNot = $state(false);
  let from = $state('-24h');
  let to = $state('');
  let minLatency = $state('');
  let group = $state('');
  let groups = $state<S['GroupInfo'][]>([]);
  $effect(() => {
    api
      .groups()
      .then((g) => (groups = g.items))
      .catch(() => {});
  });
  const groupColor = (n: string | null | undefined) => groups.find((g) => g.name === n)?.color ?? 'var(--muted)';

  // Links into the log (dashboard, clients, the nav) change the URL without remounting.
  $effect(() => {
    const p = route.params;
    name = p.get('name') ?? '';
    match = `${p.get('nameNot') === 'true' ? '!' : ''}${p.get('match') ?? 'substring'}`;
    client = p.get('client') ?? '';
    statuses = new Set((p.get('status') ?? '').split(',').filter(Boolean));
    qtype = p.get('qtype') ?? '';
    rcode = p.get('rcode') ?? '';
    clientNot = p.get('clientNot') === 'true';
    statusNot = p.get('statusNot') === 'true';
    qtypeNot = p.get('qtypeNot') === 'true';
    rcodeNot = p.get('rcodeNot') === 'true';
    from = p.get('from') === 'all' ? '' : (p.get('from') ?? '-24h');
    to = p.get('to') ?? '';
    minLatency = p.get('minLatencyMs') ?? '';
    group = p.get('group') ?? '';
  });

  // REQ: OBS-028 (ADR-219, GitHub issue #131) — a node's scope from a link (Cluster → Compare):
  // only `node:<id>` for a node of this cluster, shown as text that can be removed. The cluster's
  // nodes are read once, when a link brings a scope; until they are here, nothing is read. When they
  // can't be read, the scope goes to the server as given (it refuses a node it doesn't know); a
  // scope that isn't taken is said, never dropped in silence.
  let nodes = $state<S['ClusterNode'][] | null>(null);
  let nodesFailed = $state(false);
  let nodesAsked = false;
  $effect(() => {
    if (nodesAsked || !route.params.get('scope')?.startsWith('node:')) return;
    nodesAsked = true;
    api
      .cluster()
      .then((v) => (nodes = v.enabled ? v.nodes.filter((n) => !n.witness) : []))
      .catch(() => {
        nodesFailed = true;
        nodes = [];
      });
  });
  // The node in scope; `undefined` while the nodes load, `null` for none (or not one of ours).
  const scopeNode = $derived.by(() => {
    const s = route.params.get('scope');
    if (!s?.startsWith('node:')) return null;
    const id = s.slice('node:'.length);
    if (nodesFailed) return id ? { id, label: id } : null;
    if (nodes === null) return undefined;
    const n = nodes.find((x) => x.nodeId === id);
    return n ? { id: n.nodeId, label: n.pod || n.site || n.nodeId } : null;
  });
  // A scope in the address that isn't taken (no node of this cluster, or not a node's scope).
  const scopeNotTaken = $derived(route.params.has('scope') && scopeNode === null ? (route.params.get('scope') ?? '') : null);
  /** The address without one of its parameters (a removed filter). */
  function without(key: string) {
    const o: Record<string, string> = {};
    for (const [k, v] of route.params) if (k !== key) o[k] = v;
    navigate('/queries', o);
  }

  let rows = $state<S['QueryRow'][]>([]);
  let cursor = $state<string | undefined>();
  let scanned = $state<S['ScanStats'] | null>(null);
  let missing = $state<string[]>([]);
  let loading = $state(false);
  let error = $state<unknown>(null);
  let live = $state(false);
  let why = $state<S['QueryRow'] | null>(null);
  let explained = $state<S['Explanation'] | null>(null);
  // The configured devices, for the quick rule form's pre-fill: null until they have arrived.
  let configured = $state<S['ClientInfo'][] | null>(null);
  // REQ: FLT-005, FLT-006 (ADR-183, GitHub issue #95) — how the row's address is recognized now, as the
  // naming dialog reads it: the MAC a device there could be named by, where it comes from, and whether
  // several addresses share it, for the form's hint. Null when the read fails or leaves it out.
  let recognition = $state<S['DeviceRecognition'] | null>(null);
  let whySeq = 0;
  let whyError = $state<unknown>(null);

  function query(): Record<string, string> {
    const q = route.params;
    const o: Record<string, string> = {};
    for (const k of ['name', 'match', 'nameNot', 'client', 'clientNot', 'status', 'statusNot', 'qtype', 'qtypeNot', 'rcode', 'rcodeNot', 'from', 'to', 'minLatencyMs', 'group', 'trace']) {
      const v = q.get(k);
      if (v) o[k] = v;
    }
    if (!q.has('from')) o.from = '-24h';
    // REQ: OBS-017 — a trace ID names its own time.
    if (o.from === 'all' || o.trace) delete o.from;
    if (o.trace) delete o.to;
    // REQ: OBS-028 (ADR-219) — a node's scope only when it names one of this cluster's nodes.
    if (scopeNode) o.scope = `node:${scopeNode.id}`;
    if (o.name === undefined) delete o.match;
    // REQ: OBS-003 — a negation without its filter (an old link) is dropped, not sent: the API refuses it.
    for (const [flag, field] of [['nameNot', 'name'], ['clientNot', 'client'], ['statusNot', 'status'], ['qtypeNot', 'qtype'], ['rcodeNot', 'rcode']]) {
      if (!o[field]) delete o[flag];
    }
    return o;
  }

  // REQ: OBS-008 — only the newest load lands: a page still loading when the search changes, or
  // when Live is switched on, must not put its (older) rows into what's showing now.
  let loadSeq = 0;
  async function load(more = false) {
    const seq = ++loadSeq;
    loading = true;
    try {
      const page = await api.queries({ ...query(), limit: PAGE, cursor: more ? cursor : undefined });
      if (seq !== loadSeq) return;
      rows = more ? [...rows, ...page.items] : page.items;
      cursor = page.nextCursor ?? undefined;
      scanned = page.scanned;
      missing = page.missingNodes ?? [];
      error = null;
    } catch (e) {
      if (seq === loadSeq) error = e;
    } finally {
      if (seq === loadSeq) loading = false;
    }
  }

  // REQ: OBS-008 — Live: the server streams matching queries (SSE); rows are added in
  // batches every 250 ms and the newest MAX_LIVE are kept.
  const MAX_LIVE = 500;
  let skipped = $state(0);
  let liveState = $state<'connecting' | 'open' | 'retrying'>('connecting');

  function streamParams(): string {
    const q = query();
    const p = new URLSearchParams();
    for (const k of ['name', 'match', 'nameNot', 'client', 'clientNot', 'status', 'statusNot', 'qtype', 'qtypeNot', 'minLatencyMs']) if (q[k]) p.set(k, q[k]);
    return p.toString();
  }

  $effect(() => {
    void route.params.toString();
    // A node's scope from a link: nothing is read until it is known to be one of ours.
    if (scopeNode === undefined) return;
    if (!live) {
      void load(false);
      return;
    }
    loadSeq++; // a load still in flight is stale now
    loading = false;
    rows = [];
    cursor = undefined;
    scanned = null;
    skipped = 0;
    error = null;
    liveState = 'connecting';
    const qs = streamParams();
    const es = new EventSource(`/api/v1/queries/stream${qs ? `?${qs}` : ''}`);
    let pending: S['QueryRow'][] = [];
    es.addEventListener('query', (m) => {
      pending.push(JSON.parse((m as MessageEvent).data) as S['QueryRow']);
    });
    es.addEventListener('dropped', (m) => {
      skipped += (JSON.parse((m as MessageEvent).data) as S['TailDropped']).dropped;
    });
    es.onopen = () => (liveState = 'open');
    es.onerror = () => (liveState = 'retrying');
    const flush = setInterval(() => {
      if (pending.length === 0) return;
      rows = [...pending.reverse(), ...rows].slice(0, MAX_LIVE);
      pending = [];
    }, 250);
    return () => {
      es.close();
      clearInterval(flush);
    };
  });

  const liveIgnores = $derived(live && (route.params.has('rcode') || route.params.has('from') || route.params.has('group')));
  const liveIgnoresLink = $derived(live && (scopeNode != null || route.params.has('to')));

  function search(e?: SubmitEvent) {
    e?.preventDefault();
    navigate('/queries', {
      name: name.trim() || undefined,
      match: name.trim() && match.replace(/^!/, '') !== 'substring' ? match.replace(/^!/, '') : undefined,
      nameNot: name.trim() && match.startsWith('!') ? 'true' : undefined,
      client: client.trim() || undefined,
      clientNot: client.trim() && clientNot ? 'true' : undefined,
      status: [...statuses].join(',') || undefined,
      statusNot: statuses.size && statusNot ? 'true' : undefined,
      qtype: qtype.trim().toUpperCase() || undefined,
      qtypeNot: qtype.trim() && qtypeNot ? 'true' : undefined,
      rcode: rcode.trim().toUpperCase() || undefined,
      rcodeNot: rcode.trim() && rcodeNot ? 'true' : undefined,
      from: from === '-24h' ? undefined : from || 'all',
      to: to || undefined,
      minLatencyMs: minLatency || undefined,
      group: group || undefined,
      // While the cluster's nodes are still loading, the link's scope is kept as it is.
      scope: scopeNode ? `node:${scopeNode.id}` : scopeNode === undefined ? (route.params.get('scope') ?? undefined) : undefined,
    });
  }

  function toggleStatus(s: string) {
    const next = new Set(statuses);
    if (next.has(s)) next.delete(s);
    else next.add(s);
    statuses = next;
    search();
  }

  function clear() {
    name = '';
    match = 'substring';
    client = '';
    statuses = new Set();
    qtype = '';
    rcode = '';
    clientNot = statusNot = qtypeNot = rcodeNot = false;
    from = '-24h';
    to = '';
    minLatency = '';
    group = '';
    // Everything, a link's node and end included.
    navigate('/queries');
  }

  // API-010 — a rename shows at once: live rows are relabelled in place, a search re-runs.
  function renamed(ip: string, name: string) {
    if (live) rows = relabelRows(rows, ip, name);
    else void load();
  }

  async function explain(r: S['QueryRow']) {
    const mine = ++whySeq;
    why = r;
    explained = null;
    configured = null;
    recognition = null;
    whyError = null;
    // REQ: FLT-005, OBS-001 (ADR-231) — the row of a device recognized by client ID: the address in it may be a
    // proxy's, so there is nothing to explain from it and no identity to read for it. Only the quick rule form
    // (for the device, by its name) needs the configured devices, and only someone who makes rules sees it.
    if (r.byClientId) {
      if (can('operator')) {
        void api
          .clients()
          .then((c) => c.items)
          .catch(() => [] as S['ClientInfo'][])
          .then((items) => {
            if (mine === whySeq) configured = items;
          });
      }
      return;
    }
    // The configured devices are for the quick rule form, which only someone who makes rules sees:
    // asked beside the explanation (a read from every node that must not hold it up), and not at all
    // for anyone else. So is the address's identity, for its recognition: in a cluster that read asks
    // every node too, and only the recognition in it is this node's own. The form waits for both, so
    // its hint doesn't appear after the form does.
    const devices = can('operator')
      ? Promise.all([
          api
            .clients()
            .then((c) => c.items)
            .catch(() => [] as S['ClientInfo'][]),
          api
            .identity(r.client)
            .then((id) => id.recognition ?? null)
            .catch(() => null),
        ])
      : null;
    try {
      const x = await api.explain({ name: r.name, client: r.client, qtype: r.qtype });
      if (mine === whySeq) explained = x;
    } catch (e) {
      if (mine === whySeq) whyError = e;
      return;
    }
    if (devices)
      void devices.then(([items, rec]) => {
        if (mine !== whySeq) return;
        recognition = rec;
        configured = items;
      });
  }

  /**
   * REQ: FLT-005, FLT-017 (issue #73) — what the quick rule form starts with. A rule can name a
   * configured device, an IP, or a CIDR; never a name a router or mDNS gives an address, nor a pod's
   * `namespace/kind/name`. So, in order:
   * - a pod (this node's explanation has the workload; the shape of a name decides nothing, as a
   *   device or a router may call itself anything): its address, and today's group of the workload
   *   from the same explanation (the row's own group is the one it was logged with, which may be
   *   from before the workload was placed);
   * - the device this node's explanation recognized;
   * - a configured device the log names, when the explanation has none (the row may come from a node
   *   that recognized it by a MAC address this node can't see) and the device's own keys could be
   *   this address (`mayBeAt`: its IP holds it, or its MAC is not ruled out by the MAC the
   *   explanation knows): a name that merely equals what a router or mDNS calls another device is
   *   not that device;
   * - the address, with what the log shows for it as a label, not as the value.
   */
  function prefillOf(row: S['QueryRow'], x: S['Explanation'], devices: S['ClientInfo'][]) {
    const pod = x.client.workload ?? undefined;
    const logged = row.clientName ?? '';
    if (pod) {
      return { device: row.client, seenAs: '', workload: pod.name, workloadFrom: pod.groupFrom, group: x.client.groups[0] ?? '' };
    }
    const own = x.client.device ?? undefined;
    const named = own
      ? undefined
      : devices.find((d) => d.name.toLowerCase() === logged.toLowerCase() && mayBeAt(d, row.client, x.client.mac))?.name;
    const device = own ?? named ?? row.client;
    return {
      device,
      seenAs: device === row.client && logged ? logged : '',
      workload: '',
      workloadFrom: '',
      group: row.group ?? '',
    };
  }

  const maxMs = $derived(Math.max(1, ...rows.map((r) => r.totalMs)));
  const canOperate = $derived(can('operator'));
  // REQ: FLT-005 (ADR-245, GitHub issue #151) — one-click global Allow on blocked rows, with inline
  // status feedback and one-click Undo.
  let allowBusy = $state<Record<string, boolean>>({});
  let allowedIds = $state<Record<string, string>>({});
  let allowNotice = $state<{ domain: string; id: string; text: string } | null>(null);
  let allowError = $state<unknown>(null);

  async function quickAllow(domain: string) {
    if (allowBusy[domain] || allowedIds[domain]) return;
    allowBusy = { ...allowBusy, [domain]: true };
    allowError = null;
    const id = `r-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    try {
      const c = await api.putRule(id, {
        action: 'allow',
        domain,
        devices: [],
        groups: [],
        note: 'Allowed from query log',
      });
      allowedIds = { ...allowedIds, [domain]: id };
      allowNotice = { domain, id, text: c.impact ?? t('Allowed {domain} for everyone.', { domain }) };
    } catch (e) {
      allowError = e;
    } finally {
      allowBusy = { ...allowBusy, [domain]: false };
    }
  }

  async function undoQuickAllow(domain: string, id: string) {
    allowError = null;
    try {
      await api.deleteRule(id);
      const next = { ...allowedIds };
      delete next[domain];
      allowedIds = next;
      if (allowNotice?.id === id) allowNotice = null;
    } catch (e) {
      allowError = e;
    }
  }

  // REQ: API-005 (ADR-246, GitHub issue #152) — client-side sort of the loaded query log page.
  type LogCol = 'time' | 'client' | 'name' | 'qtype' | 'status' | 'rule' | 'totalMs';
  let logSort = $state<SortState<LogCol>>(null);
  const numLogCols = new Set<LogCol>(['time', 'totalMs']);
  const onLogSort = (k: LogCol) => (logSort = toggleSort(logSort, k, numLogCols.has(k) ? 'desc' : 'asc'));
  const shownRows = $derived(
    sortBy(rows, logSort, {
      time: (r) => r.tsUnixMicros,
      client: (r) => r.clientName ?? r.client,
      name: (r) => r.name,
      qtype: (r) => r.qtype,
      status: (r) => r.status,
      rule: (r) => r.list ?? '',
      totalMs: (r) => r.totalMs,
    }),
  );

  // REQ: OBS-003 (ADR-244, GitHub issue #161) — day separator rows appear whenever the loaded
  // rows span more than one calendar day in the active display timezone (and rows are in time order).
  const rowDays = $derived(shownRows.map((r) => logDayKey(r.time, displayTz.value)));
  const multiDay = $derived(
    (!logSort || logSort.key === 'time') && rowDays.length > 1 && new Set(rowDays).size > 1,
  );
</script>

{#snippet strong(x: string)}<strong translate="no">{x}</strong>{/snippet}

<div class="page">
  <div class="page-head">
    <h1>{t('Query log')}<HelpButton id="query-log" /></h1>
    <span class="switch-track live-toggle">
      <label class="switch"><input type="checkbox" role="switch" bind:checked={live} />{t('Live')}</label>
      <HelpButton id="live-view" />
      {#if live}<span class="badge {liveState === 'open' ? 'ok' : 'warn'}">{liveText[liveState]}</span>{/if}
    </span>
  </div>
  {#if liveIgnores}
    <div class="notice warn small">{t('The live view ignores the Rcode, Since, and Group filters; it shows new queries as they happen.')}</div>
  {/if}
  {#if liveIgnoresLink}
    <div class="notice warn small">{t('The live view shows every node, as queries happen: it ignores the node and the end the link set.')}</div>
  {/if}
  {#if scopeNotTaken != null}
    <!-- REQ: OBS-028 (ADR-219) — a link's scope that isn't taken is said, not dropped in silence. -->
    <div class="notice warn small" data-testid="scope-not-taken">
      <T ctx="queries" msg={"The link asked for <strong>{scope}</strong>, which isn't a node of this cluster now: every node is shown."} params={{ scope: scopeNotTaken }} {strong} />
      <button type="button" class="link" onclick={() => without('scope')}>{t('Dismiss')}</button>
    </div>
  {/if}
  {#if scopeNode || to}
    <!-- REQ: OBS-028 (ADR-219) — what a link (Cluster → Compare) narrowed the log to, each removable. -->
    <div class="row link-filters small">
      {#if scopeNode}
        <span class="removable" data-testid="scope-filter">
          <T ctx="queries" msg={'Only node <strong>{node}</strong>'} params={{ node: scopeNode.label }} {strong} />
          <button type="button" class="link" data-testid="scope-remove" aria-label={t('Show every node')} title={t('Show every node')} onclick={() => without('scope')}>×</button>
        </span>
      {/if}
      {#if to}
        <span class="removable" data-testid="to-filter">
          <T ctx="queries" msg={'Until <strong>{time}</strong>'} params={{ time: Number.isNaN(Date.parse(to)) ? to : logDate(to) }} {strong} />
          <button type="button" class="link" data-testid="to-remove" aria-label={t('Up to now')} title={t('Up to now')} onclick={() => without('to')}>×</button>
        </span>
      {/if}
    </div>
  {/if}
  {#if route.params.get('trace') && !live}
    <!-- REQ: OBS-017 — from a latency exemplar (Grafana) or an exported trace. -->
    <div class="notice small" data-testid="trace-filter">
      {t('The query with trace ID')} <code translate="no">{route.params.get('trace')}</code><HelpButton id="exemplars" />
      <button type="button" class="link" onclick={clear}>{t('Show all queries')}</button>
    </div>
  {/if}

  <form class="card filters" onsubmit={search}>
    <div class="fields">
      <label class="field grow">{t('Name')}
        <input name="name" placeholder={t('ads.example.com')} bind:value={name} />
      </label>
      <label class="field">{t('Match')}
        <select name="match" bind:value={match}>
          <option value="substring">{t('contains')}</option>
          <option value="exact">{t('exactly')}</option>
          <option value="suffix">{t('and subdomains')}</option>
          <option value="glob">{t('wildcard (*)')}</option>
          <option value="regex">{t('regex')}</option>
          <!-- REQ: OBS-003 (ADR-171) — the same five, negated: every query whose name does not match. -->
          <option value="!substring">{t('does not contain')}</option>
          <option value="!exact">{t('is not')}</option>
          <option value="!suffix">{t('is not, or under')}</option>
          <option value="!glob">{t('does not match wildcard')}</option>
          <option value="!regex">{t('does not match regex')}</option>
        </select>
      </label>
      <div class="pair">
        <label class="field">{t('Client')}
          <input name="client" placeholder="192.168.1.20" bind:value={client} />
        </label>
        <label class="not" title={t('Every client except this one')}><input type="checkbox" name="clientNot" bind:checked={clientNot} />{t('not')}</label>
      </div>
      <div class="pair narrow">
        <label class="field">{t('Type')}
          <input name="qtype" placeholder={t('A,AAAA')} bind:value={qtype} />
        </label>
        <label class="not" title={t('Every type except these')}><input type="checkbox" name="qtypeNot" bind:checked={qtypeNot} />{t('not')}</label>
      </div>
      <div class="pair narrow">
        <label class="field">{t('Rcode')}
          <input name="rcode" placeholder={t('NXDOMAIN')} bind:value={rcode} />
        </label>
        <label class="not" title={t('Every response code except these')}><input type="checkbox" name="rcodeNot" bind:checked={rcodeNot} />{t('not')}</label>
      </div>
      <label class="field narrow">{t('Slower than (ms)')}
        <input name="minLatency" type="number" min="0" bind:value={minLatency} />
      </label>
      {#if groups.length > 1}
        <label class="field">{t('Group')}
          <select name="group" bind:value={group} onchange={() => search()}>
            <option value="">{t('any')}</option>
            {#each groups as g (g.name)}<option value={g.name} translate="no">{g.name}</option>{/each}
          </select>
        </label>
      {/if}
      <label class="field">{t('Since')}
        <select name="from" bind:value={from} onchange={() => search()}>
          <!-- REQ: OBS-028 (ADR-219) — a start from a link (an RFC 3339 time) is one of the choices. -->
          {#if from && !RANGES.some((r) => r.v === from)}
            <option value={from}>{t('from {time}', { time: Number.isNaN(Date.parse(from)) ? from : logDate(from, displayTz.value) })}</option>
          {/if}
          {#each RANGES as r (r.v)}<option value={r.v}>{r.l}</option>{/each}
        </select>
      </label>
      <!-- REQ: OBS-003 (ADR-244, GitHub issue #161) — display timezone for the query log, persisted in this browser. -->
      <label class="field">{t('Timezone')}
        <select name="tz" data-testid="qlog-tz" value={displayTz.value} onchange={(e) => setDisplayTz((e.currentTarget as HTMLSelectElement).value)}>
          <option value="">{t('Local ({tz})', { tz: localTz })}</option>
          <option value="UTC" translate="no">UTC</option>
          {#each tzZones as z (z)}<option value={z} translate="no">{z}</option>{/each}
        </select>
      </label>
    </div>
    <div class="row">
      <button type="button" class="chip" data-testid="status-not" aria-pressed={statusNot} title={t('Every status except the ones chosen')} onclick={() => { statusNot = !statusNot; if (statuses.size) search(); }}>{t('not')}</button>
      {#each STATUSES as s (s)}
        <button type="button" class="chip" translate="no" aria-pressed={statuses.has(s)} onclick={() => toggleStatus(s)}>{s}</button>
      {/each}
      <span class="spacer"></span>
      <button type="button" onclick={clear}>{t('Clear')}</button>
      <button type="submit" class="primary">{t('Search')}</button>
    </div>
  </form>

  <ErrorNote {error} />
  <ErrorNote error={allowError} />
  {#if allowNotice}
    <!-- REQ: FLT-005 (ADR-245, GitHub issue #151) — confirmation with Undo and link to Quick rules. -->
    <div class="notice ok small row" role="status" data-testid="quick-allow-notice">
      <span>{allowNotice.text}</span>
      <span class="spacer"></span>
      <button type="button" class="link" onclick={() => allowNotice && undoQuickAllow(allowNotice.domain, allowNotice.id)}>{t('Undo')}</button>
      <a href="#/rules">{t('Quick rules')}</a>
      <button type="button" class="link" onclick={() => (allowNotice = null)}>{t('Dismiss')}</button>
    </div>
  {/if}

  <section class="card">
    {#if rows.length === 0 && !loading}
      <p class="empty">{t('No queries match.')}</p>
    {:else}
      <div class="table-wrap">
        <table class="log">
          <thead>
            <tr>
              <SortTh key="time" label={t('Time')} sort={logSort} onsort={onLogSort} />
              <SortTh key="client" label={t('Client')} sort={logSort} onsort={onLogSort} />
              <SortTh key="name" label={t('Name')} sort={logSort} onsort={onLogSort} />
              <SortTh key="qtype" label={t('Type')} sort={logSort} onsort={onLogSort} />
              <SortTh key="status" label={t('Status')} sort={logSort} onsort={onLogSort} />
              <SortTh key="rule" label={t('Rule')} sort={logSort} onsort={onLogSort} />
              <SortTh key="totalMs" label={t('Time taken')} sort={logSort} onsort={onLogSort} num />
              <th></th>
            </tr>
          </thead>
          <tbody>
            {#each shownRows as r, i (r.tsUnixMicros + ':' + i)}
              {#if multiDay && (i === 0 || rowDays[i] !== rowDays[i - 1])}
                <tr class="day-sep" data-testid="day-sep">
                  <td colspan="8">{logDayLabel(r.time, displayTz.value)}{#if displayTz.value} <span class="muted" translate="no">· {displayTz.value}</span>{/if}</td>
                </tr>
              {/if}
              <tr>
                <td class="nowrap" title={logDateTimeTz(r.time, displayTz.value)}>
                  {logTime(r.time, displayTz.value)}
                  {#if r.node}<div class="muted small" title={nodeTip}><span translate="no">{r.node}</span></div>{/if}
                </td>
                <td class="nowrap">
                  <ClientChip ip={r.client} name={r.clientName} byClientId={r.byClientId ?? false} onchanged={(n) => renamed(r.client, n)} />
                  <!-- REQ: OBS-001 (ADR-231) — a device recognized by client ID: the address its query came from, as text. -->
                  {#if r.byClientId}<div class="muted small" translate="no" data-testid="client-address">{r.client}</div>{/if}
                  {#if r.group}<div class="group-chip small" style:--gc={groupColor(r.group)} translate="no">{r.group}</div>{/if}
                </td>
                <td class="name mono"><span class="nmi"><DomainIcon name={r.name} quiet={r.status === 'blocked'} /><span>{r.name}</span></span></td>
                <td translate="no">{r.qtype}</td>
                <td translate="no">
                  <StatusBadge value={r.status} />
                  {#if r.rcode && r.rcode !== 'NOERROR'}<div><StatusBadge value={r.rcode} /></div>{/if}
                  <!-- REQ: OBS-001, OBS-003 (ADR-244) — the winning upstream whose answer was used. -->
                  {#if r.upstream}<div class="muted small" data-testid="row-upstream" title={upstreamTip}>{r.upstream}</div>{/if}
                </td>
                <td class="small" translate="no">{#if r.list}{r.list}<div class="muted">{r.rule}</div>{:else}<span class="muted">–</span>{/if}</td>
                <td class="num">
                  {ms(r.totalMs)}
                  <div class="timing" title={t('upstream {upstream} of {total}', { upstream: ms(r.upstreamMs), total: ms(r.totalMs) })}>
                    <span class="own" style:width={`${((r.totalMs - r.upstreamMs) / maxMs) * 100}%`}></span>
                    <span class="up" style:width={`${(r.upstreamMs / maxMs) * 100}%`}></span>
                  </div>
                </td>
                <td class="nowrap">
                  <span class="row-actions">
                    <button class="link" onclick={() => explain(r)}>{whyText}</button>
                    {#if canOperate && r.status === 'blocked'}
                      {#if allowedIds[r.name]}
                        <span class="badge ok" data-testid="quick-allowed">{allowedText}</span>
                      {:else}
                        <button
                          type="button"
                          class="small"
                          data-testid="quick-allow"
                          disabled={!!allowBusy[r.name]}
                          title={t('Allow {name} for everyone', { name: r.name })}
                          aria-label={t('Allow {name}', { name: r.name })}
                          onclick={() => quickAllow(r.name)}
                        >{allowBusy[r.name] ? allowingText : allowText}</button>
                      {/if}
                    {/if}
                  </span>
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    <div class="row foot">
      <span class="muted small">
        {#if live}
          {t('{n} live rows (newest {max} kept)', { n: num(rows.length), max: MAX_LIVE })}{#if skipped}{` ${t('· {n} matching queries skipped to keep up', { n: num(skipped) })}`}{/if}
        {:else}
          {t('{n} rows', { n: num(rows.length) })}{#if missing.length}{` ${t('· not reached: {nodes}', { nodes: missing.join(', ') })}`}{/if}{#if scanned}{` ${t('· searched {read} of {total} blocks in {segments} hourly files', { read: num(scanned.blocksRead), total: num(scanned.blocksTotal), segments: num(scanned.segments) })}`}{/if}
        {/if}
      </span>
      <span class="spacer"></span>
      {#if cursor && !live}
        <button onclick={() => load(true)} disabled={loading}>{loading ? t('Loading…') : t('Older')}</button>
      {/if}
    </div>
  </section>
</div>

{#if why}
  <Drawer title={t('Explain & rule: {name}', { name: why.name })} onclose={() => (why = null)}>
    <ErrorNote error={whyError} />
    {#if why.byClientId}
      <!-- REQ: FLT-005, OBS-001 (ADR-231) — no explanation (the address may be a proxy's: the row says the device has a
           client ID, not how the query was recognized): what the row is, and the quick rule form for the device, by its name. -->
      <p class="muted small" data-testid="why-client-id">
        <T
          ctx="queries"
          msg={'<strong>{device}</strong> has a client ID, and this query is shown as that device. The log has it from <strong>{address}</strong>, which may be a proxy or a tunnel that many devices use, so it is not explained from an address.'}
          params={{ device: why.clientName ?? '', address: why.client }}
          {strong}
        />
      </p>
      {#if can('operator')}
        <section class="card quick-card">
          <h2>{t('Make a quick rule')}<HelpButton id="quick-rules" /></h2>
          {#if configured}
            <QuickRuleForm domain={why.name} device={why.clientName ?? ''} address={why.client} group={why.group ?? ''} sharedAddress known={configured} />
          {:else}
            <p class="muted small" role="status">{t('Loading devices…')}</p>
          {/if}
        </section>
      {/if}
      <div class="quick-card"><CacheCard name={why.name} compact /></div>
    {:else if explained}
      <p class="muted small">
        {#if why.list}
          <T ctx="queries" msg={'Explains how this query would be handled now; lists or settings may have changed since {time}. Logged as <strong>{status}</strong> by {list}.'} params={{ time: logDateTimeTz(why.time, displayTz.value), status: why.status, list: why.list }} {strong} />
        {:else if why.upstream}
          <T ctx="queries" msg={'Explains how this query would be handled now; lists or settings may have changed since {time}. Logged as <strong>{status}</strong> via {upstream}.'} params={{ time: logDateTimeTz(why.time, displayTz.value), status: why.status, upstream: why.upstream }} {strong} />
        {:else}
          <T ctx="queries" msg={'Explains how this query would be handled now; lists or settings may have changed since {time}. Logged as <strong>{status}</strong>.'} params={{ time: logDateTimeTz(why.time, displayTz.value), status: why.status }} {strong} />
        {/if}
      </p>
      <ExplainView x={explained} />
      {#if can('operator')}
        <!-- REQ: FLT-005 (T6.12) — act on it: a quick rule for this device or its group. -->
        <section class="card quick-card">
          <h2>{t('Make a quick rule')}<HelpButton id="quick-rules" /></h2>
          {#if configured}
            {@const pre = prefillOf(why, explained, configured)}
            <!-- REQ: FLT-005, FLT-017 (issue #73) — what a rule can name; see prefillOf. -->
            <QuickRuleForm
              domain={why.name}
              device={pre.device}
              address={why.client}
              seenAs={pre.seenAs}
              workload={pre.workload}
              workloadFrom={pre.workloadFrom}
              group={pre.group}
              mac={recognition?.mac ?? ''}
              macFrom={recognition?.macFrom ?? ''}
              macShared={recognition?.macShared ?? false}
              known={configured}
            />
          {:else}
            <p class="muted small" role="status">{t('Loading devices…')}</p>
          {/if}
        </section>
      {/if}
      <!-- REQ: DNS-006 (T6.13) — what the cache holds for this name, and flushing it. -->
      <div class="quick-card"><CacheCard name={why.name} compact /></div>
    {:else if !whyError}
      <p class="muted">{t('Loading…')}</p>
    {/if}
  </Drawer>
{/if}

<style>
  /* REQ: OBS-039 — the mark and the name on one line; a long name wraps beside the mark. */
  .nmi {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    max-width: 100%;
  }
  .nmi > span:last-child {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .filters {
    display: grid;
    gap: 10px;
  }
  .fields {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
  }
  .fields .grow {
    flex: 2 1 220px;
  }
  .fields .field {
    flex: 1 1 130px;
  }
  .fields .narrow {
    flex: 1 1 90px;
  }
  /* A filter and its "not" box stay together when the row wraps. */
  .pair {
    display: flex;
    align-items: flex-end;
    gap: 6px;
    flex: 1 1 150px;
  }
  .pair.narrow {
    flex-basis: 110px;
  }
  .pair .field {
    flex: 1 1 auto;
    min-width: 0;
  }
  .not {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding-bottom: 8px;
    font-size: 12.5px;
    color: var(--muted);
    white-space: nowrap;
  }
  .chip {
    min-height: 28px;
    padding: 2px 10px;
    border-radius: 999px;
    font-size: 12.5px;
  }
  .chip[aria-pressed='true'] {
    background: var(--accent);
    color: var(--accent-text);
    border-color: var(--accent);
  }
  .log td {
    font-size: 13px;
  }
  .log tr.day-sep td {
    background: var(--bg-soft, var(--surface-2, rgba(128, 128, 128, 0.08)));
    font-size: 12px;
    font-weight: 600;
    padding: 6px 10px;
    color: var(--text);
  }
  .nowrap {
    white-space: nowrap;
  }
  .row-actions {
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .name {
    word-break: break-all;
    min-width: 160px;
  }
  .timing {
    display: flex;
    justify-content: flex-end;
    height: 4px;
    margin-top: 3px;
    min-width: 60px;
  }
  .timing .own {
    background: var(--s-cached);
  }
  .timing .up {
    background: var(--s-forwarded);
  }
  .foot {
    margin-top: 10px;
  }
  .link-filters {
    gap: 6px 14px;
    flex-wrap: wrap;
    margin-bottom: 8px;
  }
  .removable {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
  }
  .quick-card {
    margin-top: 16px;
  }
</style>
