// REQ: OBS-040, OBS-045, API-012, API-005 (ADR-225) — the Service health page in the browser: what each answer of the overview
// shows (healthy, degraded, severe; every state of a node; no data; a cold start; no distinct clients; a summary; a refusal), the
// words it writes from codes (an unknown code is the server's English, marked `lang="en"`), the rows it keys, the phone and the
// dark theme, what a screen reader is told when the level changes, the `Look` links, and the names it marks `translate="no"`. The
// overview is mocked (a one-node test server has no cluster to show); the last test reads the real one. The load rule (how often
// the page asks) is in 12-health-poll.spec.ts. Expects the state 1-ui.spec.ts leaves (the admin), as 8-i18n-pages.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { failOnPageErrors } from './page-errors';
import { coded, event, node, overview, problem, rich, summary, upstream, type Overview } from './health-fixtures';

failOnPageErrors(test);
test.use({ viewport: { width: 1440, height: 1000 } });

const ADMIN = { user: 'admin', pass: 'correct horse battery' };

async function signIn(page: Page) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(ADMIN.user);
  await page.getByLabel('Password', { exact: true }).fill(ADMIN.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

type Reply = { status?: number; json?: unknown };
type Seen = { url: string; range: string; at: number }[];

/** Mocks the overview: `reply(range, n)` answers the n-th request (1 for the first). Returns what was asked. */
async function mockOverview(page: Page, reply: (range: string, n: number) => Reply): Promise<Seen> {
  const seen: Seen = [];
  await page.route('**/api/v1/health/overview**', (route) => {
    const u = new URL(route.request().url());
    const range = u.searchParams.get('range') ?? '';
    seen.push({ url: route.request().url(), range, at: Date.now() });
    const r = reply(range, seen.length);
    if (r.status && r.status >= 400) return route.fulfill({ status: r.status, contentType: 'application/problem+json', body: JSON.stringify(r.json) });
    return route.fulfill({ json: r.json });
  });
  return seen;
}

async function openHealth(page: Page, hash = '#/health') {
  await signIn(page);
  await page.goto(`/${hash}`);
  await expect(page.getByTestId('mon-status')).toBeVisible();
}

const answer = (o: Overview) => (): Reply => ({ json: o });
const norm = (s: string) => s.replace(/[  ]/g, ' ');
const clockEn = (unix: number) => norm(new Date(unix * 1000).toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' }));
const row = (page: Page, name: string) => page.getByTestId(`mon-node-${name}`);
const tile = (page: Page, key: string) => page.getByTestId(`mon-signal-${key}`);

// ---- The three levels

test('obs_040 the page shows a healthy service: the verdict, five signals, the evidence, and no changes', async ({ page }) => {
  await mockOverview(page, answer(overview()));
  await openHealth(page);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(/^Service health/);
  // The menu entry is the second of the Monitor section, after the Dashboard.
  await expect(page.locator('nav.side a.nav').nth(0)).toHaveText('Dashboard');
  await expect(page.locator('nav.side a.nav').nth(1)).toHaveText('Health');
  await expect(page.locator('nav.side a.nav').nth(1)).toHaveAttribute('aria-current', 'page');

  const banner = page.getByTestId('mon-status');
  await expect(banner).toHaveAttribute('data-level', 'healthy');
  await expect(banner).toContainText('Healthy');
  // The sentence is written from the code: the server's own words (which are not the English of the message) never show.
  await expect(banner).toContainText('Every node answers and every upstream is healthy');
  await expect(banner).not.toContainText('never shows this english');
  // The banner is a section labelled by its heading, and not a live region itself.
  await expect(banner).toHaveAttribute('aria-labelledby', 'mon-status-h');
  await expect(banner).not.toHaveAttribute('aria-live', /.*/);

  await expect(page.locator('[data-testid^="mon-signal-"]')).toHaveCount(5);
  await expect(tile(page, 'resolution')).toContainText('99.90%');
  await expect(tile(page, 'resolution')).toContainText('answered without error');
  await expect(tile(page, 'resolution')).toHaveAttribute('aria-label', 'Resolution: 99.90%, answered without error (Healthy)');
  await expect(tile(page, 'latency')).toContainText('≈ 25 ms');
  await expect(tile(page, 'latency')).toContainText('p50 ≈ 250 µs');
  await expect(tile(page, 'latency')).toContainText('objective: 99% under 250 ms');
  await expect(tile(page, 'nodes')).toContainText('2 of 2');
  await expect(tile(page, 'nodes')).toContainText('answering');
  await expect(tile(page, 'upstreams')).toContainText('2 of 2');
  await expect(tile(page, 'upstreams')).toContainText('healthy');
  // Distinct clients are not recorded yet: a dash and the reason, never a number, and no chart.
  await expect(tile(page, 'clients')).toContainText('–');
  await expect(tile(page, 'clients')).toContainText("Distinct clients over time aren't recorded yet");
  await expect(tile(page, 'clients')).not.toHaveAttribute('data-level', /.*/);
  await expect(page.getByTestId('mon-chart-clients').locator('figure')).toHaveCount(0);

  // Charts: answers by node, failed answers, latency; the upstreams' answers.
  await expect(page.locator('figure.sc')).toHaveCount(4);
  await expect(page.getByTestId('mon-chart-answers').getByRole('heading', { level: 3 })).toHaveText('Answers per second by node');
  await expect(page.getByTestId('mon-chart-answers').locator('.legend')).toContainText('alpha');
  // The names in a legend are data; the words of the other charts are the page's.
  await expect(page.getByTestId('mon-chart-answers').locator('.legend li span').first()).toHaveAttribute('translate', 'no');
  await expect(page.getByTestId('mon-chart-failed').locator('.legend li span').first()).not.toHaveAttribute('translate', 'no');
  await expect(page.getByTestId('mon-chart-failed').locator('.legend')).toContainText('SERVFAIL from an upstream');
  await expect(page.getByTestId('mon-chart-failed').locator('.legend')).toContainText('Served stale');
  await expect(page.getByTestId('mon-chart-latency').locator('.legend')).toContainText('p95');
  await expect(row(page, 'alpha')).toContainText('this node');
  await expect(row(page, 'alpha')).toContainText('primary');
  await expect(row(page, 'beta')).toContainText('Answering');
  await expect(page.getByTestId('mon-up-up:quad-one')).toContainText('DoT');
  await expect(page.getByTestId('mon-up-up:fast-two')).toContainText('DoH');
  await expect(page.getByTestId('mon-events').or(page.getByText('No changes in this range.'))).toBeVisible();
  await expect(page.getByText('No changes in this range.')).toBeVisible();
  // Nothing says the server is "Collecting": the history is whole.
  await expect(page.getByTestId('mon-collecting')).toHaveCount(0);
});

test('obs_040 a degraded service says what is wrong, what cleared earlier, and the nodes in maintenance', async ({ page }) => {
  const from = Math.floor(Date.now() / 1000) - 7200;
  const o = overview({
    level: 'degraded',
    headline: coded('upstream_down', 'the server words', { upstream: 'quad-one', state: 'open', node: 'beta' }),
    detail: [coded('servfail_rate', 'the server words', { pct: 6.2, total: 500 }), coded('rate_limited', 'the server words', { total: 1200 })],
    earlier: { level: 'degraded', fromUnixSeconds: from, toUnixSeconds: from + 900, text: coded('earlier_servfail_rate', 'the server words', { pct: 7.5, from, to: from + 900 }) },
    maintenance: [{ by: 'alice', node: 'gamma', reason: 'SD card swap', secondsLeft: 3000, since: new Date(from * 1000).toISOString(), until: new Date((from + 7000) * 1000).toISOString() }],
    signals: {
      resolution: { burning: false, level: 'degraded', minQueries: 50, queries: 30, windowSeconds: 300, servfailPct: 6.2, stalePct: 0, successPct: 93.8, targetPct: 99.5 },
      upstreams: { benched: 1, healthy: 1, level: 'degraded', total: 2 },
    },
    upstreams: [upstream({ name: 'quad-one', breaker: 'open', benchedOn: ['beta'], successPct: 93.2 }), upstream({ name: 'fast-two', transport: 'doh' })],
  });
  await mockOverview(page, answer(o));
  await openHealth(page);
  const banner = page.getByTestId('mon-status');
  await expect(banner).toHaveAttribute('data-level', 'degraded');
  await expect(banner).toContainText('Degraded');
  await expect(banner).toContainText('Upstream quad-one is benched: its circuit breaker is open (on beta)');
  await expect(banner).toContainText('6.2% of the last 500 queries got SERVFAIL');
  await expect(banner).toContainText('1,200 queries were rate-limited in the last 5 minutes');
  await expect(page.getByTestId('mon-earlier')).toContainText('Earlier: SERVFAIL and stale answers reached 7.5% of queries from');
  await expect(page.getByTestId('mon-maintenance')).toContainText('1 node in maintenance until');
  await expect(page.getByTestId('mon-maintenance')).toContainText('(SD card swap)');
  // The tile's own level (the server's), not the banner's, sets the glyph and the colour.
  await expect(tile(page, 'resolution')).toHaveAttribute('data-level', 'degraded');
  await expect(tile(page, 'resolution').locator('.sv')).toHaveClass(/warn/);
  await expect(tile(page, 'resolution').locator('.glyph.degraded')).toHaveCount(1);
  await expect(tile(page, 'resolution')).toContainText('93.80%');
  await expect(tile(page, 'upstreams')).toContainText('1 of 2');
  await expect(tile(page, 'upstreams')).toContainText('quad-one benched');
  await expect(tile(page, 'nodes')).toHaveAttribute('data-level', 'healthy');
  await expect(page.getByTestId('mon-up-up:quad-one')).toContainText('Benched');
  await expect(page.getByTestId('mon-up-up:quad-one')).toContainText('benched on beta');
  // The page judges no colour of its own: a low success is a number, not a red one.
  await expect(page.getByTestId('mon-up-up:quad-one')).toContainText('93.2%');
  const colour = (id: string) => page.getByTestId(id).locator('.num').nth(1).evaluate((e) => getComputedStyle(e).color);
  expect(await colour('mon-up-up:quad-one')).toBe(await colour('mon-up-up:fast-two'));
});

test('obs_040 a severe service is red with the octagon, and a tile can differ from the banner in the server own way', async ({ page }) => {
  const o = overview({
    level: 'severe',
    headline: coded('upstream_group_down', 'the server words', { group: 'default', upstreams: 'quad-one, fast-two' }),
    signals: {
      resolution: { burning: false, level: 'severe', minQueries: 50, queries: 900, windowSeconds: 300, servfailPct: 40, stalePct: 0, successPct: 60, targetPct: 99.5 },
      upstreams: { benched: 2, healthy: 0, level: 'severe', total: 2 },
      nodes: { answering: 2, level: 'healthy', maintenance: 0, noContact: 0, notAnswering: 0, total: 2, unreachable: 0 },
    },
    upstreams: [upstream({ name: 'quad-one', breaker: 'open' }), upstream({ name: 'fast-two', transport: 'doh', breaker: 'open' })],
  });
  await mockOverview(page, answer(o));
  await openHealth(page);
  const banner = page.getByTestId('mon-status');
  await expect(banner).toHaveAttribute('data-level', 'severe');
  await expect(banner.locator('.glyph.severe')).toHaveCount(1);
  await expect(banner).toContainText('No upstream of group default answers (quad-one, fast-two)');
  await expect(tile(page, 'resolution').locator('.sv')).toHaveClass(/bad/);
  await expect(tile(page, 'upstreams')).toContainText('0 of 2');
  await expect(tile(page, 'upstreams')).toContainText('quad-one, fast-two benched');
});

// ---- Nodes: what was measured

test('obs_040 every state of a node is said as measured: not heard from is never down, a link problem is not a node problem', async ({ page }) => {
  const nodes = rich().nodes ?? [];
  const o = overview({
    level: 'degraded',
    nodes,
    missing: [{ node: 'eta', reason: 'older_version' }],
    signals: { nodes: { answering: 3, level: 'degraded', maintenance: 1, noContact: 1, notAnswering: 1, total: 8, unreachable: 1 } },
  });
  await mockOverview(page, answer(o));
  await openHealth(page);

  // unreachable: nothing says whether it answers DNS. A neutral circle, never red, never "down".
  const beta = row(page, 'beta');
  await expect(beta).toContainText('Not heard from by any node');
  await expect(beta.locator('.st')).toHaveAttribute('title', 'Nothing says whether it answers DNS');
  await expect(beta.locator('.glyph.unknown')).toHaveCount(1);
  await expect(beta.locator('.glyph.severe')).toHaveCount(0);
  await expect(beta).not.toContainText(/down|Not answering/i);
  // not_answering: it says it can't, and the page shows why.
  const gamma = row(page, 'gamma');
  await expect(gamma).toContainText('Not answering');
  await expect(gamma).toContainText('not ready, a listener check fails');
  await expect(gamma.locator('.glyph.severe')).toHaveCount(1);
  await expect(gamma).toContainText('2 unclean restarts in the last hour');
  // The configuration error of a node is the server's own English, marked as such.
  await expect(gamma.locator('[lang="en"]')).toContainText('configuration not applied: the server words');
  // no_contact: linked to this node and not heard here, heard by another.
  const delta = row(page, 'delta');
  await expect(delta).toContainText('Link problem');
  await expect(delta.locator('.glyph.degraded')).toHaveCount(1);
  await expect(delta).toContainText('heard by epsilon');
  await expect(delta).toContainText('heard 40s ago');
  // maintenance is not a problem tone; left is muted.
  await expect(row(page, 'epsilon')).toContainText('In maintenance');
  await expect(row(page, 'epsilon').locator('.glyph.info')).toHaveCount(1);
  await expect(row(page, 'zeta')).toContainText('Left');
  await expect(row(page, 'zeta')).toContainText('resolver pod');
  await expect(row(page, 'zeta').locator('.glyph.unknown')).toHaveCount(1);
  // An older version: its history says so, its state still comes from the heartbeat, and it is in the partial notice.
  const eta = row(page, 'eta');
  await expect(eta).toContainText('Answering');
  await expect(eta).toContainText('Older version: no history');
  await expect(eta).toContainText('differs from the primary');
  await expect(eta.locator('.ver .vn')).toHaveText('0.8.0');
  await expect(page.getByTestId('mon-partial')).toContainText("eta didn't answer the cluster read");
  await expect(page.getByTestId('mon-partial')).toContainText('Their DNS state below comes from heartbeats.');
  // "no data" in the legend of a node whose numbers are missing, never a 0 or a flat line.
  await expect(page.getByTestId('mon-chart-answers').locator('.legend li').filter({ hasText: 'beta' })).toContainText('no data');
  // Both the tile and the rows are the server's: the tile's level is its own.
  await expect(tile(page, 'nodes')).toContainText('3 of 8');
  await expect(tile(page, 'nodes')).toContainText('1 not answering');
  await expect(tile(page, 'nodes')).toContainText('1 not heard from');
  await expect(tile(page, 'nodes')).not.toContainText('link problem');
});

test('obs_040 a strip of states is drawn only for a node that has runs, with its words for a screen reader and a time axis', async ({ page }) => {
  const o = overview();
  const t0 = o.fromUnixSeconds + 3600;
  const beta = (o.nodes ?? [])[1];
  beta.runs = [
    { fromUnixSeconds: o.fromUnixSeconds, toUnixSeconds: t0, state: 'answering' },
    { fromUnixSeconds: t0, toUnixSeconds: t0 + 900, state: 'not_answering' },
    { fromUnixSeconds: t0 + 900, toUnixSeconds: o.toUnixSeconds, state: 'answering' },
  ];
  await mockOverview(page, answer(o));
  await openHealth(page);
  const strip = row(page, 'beta').locator('.strip');
  await expect(strip).toHaveAttribute('role', 'img');
  await expect(strip).toHaveAttribute('aria-label', /^beta: Not answering .+–.+ \(15m\)$/);
  await expect(strip.locator('.run.down')).toHaveCount(1);
  await expect(page.getByTestId('mon-nodes').locator('.axis')).toHaveCount(1);
  // The other node has none, and a page with no runs at all has no axis.
  await expect(row(page, 'alpha').locator('.strip')).toHaveCount(0);
  await page.unroute('**/api/v1/health/overview**');
  await mockOverview(page, answer(overview()));
  await page.reload();
  await expect(page.getByTestId('mon-status')).toBeVisible();
  await expect(page.locator('.strip')).toHaveCount(0);
  await expect(page.locator('.axis')).toHaveCount(0);
});

test('obs_040 a node whose history is missing, unavailable or older says why, in words', async ({ page }) => {
  await mockOverview(page, answer(rich()));
  await openHealth(page);
  await expect(row(page, 'theta')).toContainText('History missing (no answer within 2 s)');
  await expect(row(page, 'iota')).toContainText("History unavailable: The history store couldn't be read");
  await expect(page.getByTestId('mon-partial')).toContainText("eta, theta didn't answer the cluster read");
});

test('obs_040 one node: the chart is not split by node, the table has one row, and the cluster link stays', async ({ page }) => {
  const one = node({ id: 'local', name: 'home', role: 'standalone', thisNode: true, observer: 'home' }, 72, 12);
  await mockOverview(page, answer(overview({ nodes: [one] })));
  await openHealth(page);
  await expect(page.getByTestId('mon-chart-answers').getByRole('heading', { level: 3 })).toHaveText('Answers per second');
  await expect(page.locator('[data-testid^="mon-node-"]')).toHaveCount(1);
  await expect(row(page, 'home')).toContainText('standalone');
  await expect(page.getByTestId('mon-partial')).toHaveCount(0);
  await expect(page.getByTestId('mon-nodes').getByRole('link', { name: 'Cluster' })).toHaveAttribute('href', '#/cluster');
});

// ---- No data

test('obs_040 with no answers recorded the charts give way to one notice, and the rest still shows', async ({ page }) => {
  const o = overview({
    level: 'degraded',
    noAnswers: true,
    reasons: [{ code: 'history_unavailable', level: 'degraded', summary: 'the server words', node: 'alpha', params: { op: 'open', failures: 1 } }],
    headline: coded('history_unavailable', 'the server words', { op: 'open', failures: 1, node: 'alpha' }),
  });
  await mockOverview(page, answer(o));
  await openHealth(page);
  await expect(page.getByTestId('mon-unavailable')).toContainText("The history store couldn't be opened (on alpha)");
  await expect(page.locator('figure.sc')).toHaveCount(0);
  // Tiles, nodes, upstreams, changes and checks still show.
  await expect(tile(page, 'nodes')).toContainText('2 of 2');
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  await expect(page.getByTestId('mon-upstreams')).toBeVisible();
  await expect(page.getByText('No changes in this range.')).toBeVisible();
});

test('obs_040 with no answers and no reason for it, the notice says nothing is recorded yet', async ({ page }) => {
  await mockOverview(page, answer(overview({ noAnswers: true })));
  await openHealth(page);
  await expect(page.getByTestId('mon-unavailable')).toHaveText('No answers are recorded for this range yet.');
});

test('obs_040 a cold start: the page says since when, and the charts begin at the first bucket with data', async ({ page }) => {
  const o = overview({ nullLeading: 20 });
  await mockOverview(page, answer(o));
  await openHealth(page);
  const since = o.collectingSinceUnixSeconds as number;
  await expect(page.getByTestId('mon-collecting')).toContainText('Collecting since');
  await expect(page.getByTestId('mon-collecting')).toContainText(': the charts fill in as data arrives.');
  const chart = page.getByTestId('mon-chart-answers');
  await chart.getByRole('button', { name: 'Table' }).click();
  // The table starts at that time, and no row before it holds a 0.
  await expect(chart.locator('.table-view tbody tr').first().locator('td').first()).toContainText(clockEn(since));
  await expect(chart.locator('.table-view tbody tr').first().locator('td.num').first()).not.toHaveText(/^0/);
});

test('obs_040 a bucket with no data is no data in the legend and the table, and a gap in the line, never 0', async ({ page }) => {
  const o = overview();
  const qps = (o.nodes?.[1].qps ?? []).map((v, i) => (i >= 40 && i < 50 ? null : v));
  await mockOverview(page, answer(overview({ nodes: [node({ id: 'n-a', name: 'alpha', role: 'primary', thisNode: true }), node({ id: 'n-b', name: 'beta', qps })] })));
  await openHealth(page);
  const chart = page.getByTestId('mon-chart-answers');
  await chart.getByRole('button', { name: 'Table' }).click();
  await expect(chart.locator('.table-view tbody td.num', { hasText: 'no data' }).first()).toBeVisible();
  await expect(chart.locator('.table-view tbody td.num', { hasText: /^0$/ })).toHaveCount(0);
});

// ---- Distinct clients

test('obs_040 at query-log privacy level 2 the clients tile says so, with no chart and no number', async ({ page }) => {
  const o = overview({ signals: { clients: { available: false, masked: false, saturated: false, active: null, peak: null, note: coded('clients_privacy', 'the server words', { privacyLevel: 2 }) } } });
  await mockOverview(page, answer(o));
  await openHealth(page);
  await expect(tile(page, 'clients')).toContainText("Distinct clients aren't kept at query-log privacy level 2");
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('–');
  await expect(page.getByTestId('mon-clients-note')).toContainText("Distinct clients aren't kept at query-log privacy level 2");
  await expect(page.getByTestId('mon-chart-clients').locator('figure')).toHaveCount(0);
});

test('obs_040 when distinct clients are recorded the tile counts them, or more when a node is at its cap, and the chart appears', async ({ page }) => {
  const clients = { available: true, masked: true, saturated: true, orMore: true, windowSeconds: 300, active: 4096, peak: 4096, note: coded('clients_masked', 'server masked') };
  const clientsSeries = Array.from({ length: 72 }, (_, i) => (i === 71 ? null : i === 70 ? 4096 : 20 + (i % 7)));
  const clientsOrMore = Array.from({ length: 72 }, (_, i) => i === 70);
  const o = overview({ signals: { clients }, series: { clients: clientsSeries, clientsOrMore } });
  await mockOverview(page, answer(o));
  await openHealth(page);
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('4,096 or more');
  await expect(tile(page, 'clients')).toContainText('now · peak 4,096 or more');
  await expect(tile(page, 'clients')).toContainText('addresses, not devices');
  await expect(page.getByTestId('mon-chart-clients').locator('figure.sc')).toHaveCount(1);
  await expect(page.getByTestId('mon-chart-clients')).toContainText('distinct devices per 5 min');
  await expect(page.getByTestId('mon-clients-note')).toContainText('Counts are source addresses, not devices; recent traffic looks masked');
});

test('obs_041 exact counts, about N past a dozen, earlier capped peak does not mark exact active as or more, and table marks lower bounds', async ({ page }) => {
  // 1. Small exact count (<= 12).
  const small = overview({
    signals: { clients: { available: true, masked: false, saturated: false, orMore: false, windowSeconds: 300, active: 8, peak: 12, note: null } },
    series: {
      clients: Array.from({ length: 72 }, (_, i) => (i === 71 ? null : i === 70 ? 8 : 12)),
      clientsOrMore: Array.from({ length: 72 }, () => false),
    },
  });
  await mockOverview(page, answer(small));
  await openHealth(page);
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('8');
  await expect(tile(page, 'clients')).toContainText('now · peak 12');

  // 2. Earlier slot hit cap (4,096 or more), newest closed slot is exact (37 -> "about 37", NOT "37 or more").
  const cappedEarlier = overview({
    range: '24h',
    signals: { clients: { available: true, masked: false, saturated: true, orMore: true, windowSeconds: 300, active: 37, peak: 4096, note: coded('clients_at_least', 'server at least') } },
    series: {
      clients: Array.from({ length: 288 }, (_, i) => (i === 287 ? null : i === 100 ? 4096 : i === 286 ? 37 : 25)),
      clientsOrMore: Array.from({ length: 288 }, (_, i) => i === 100),
    },
  });
  await page.unrouteAll();
  await mockOverview(page, answer(cappedEarlier));
  await page.goto('/#/health?range=24h');
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('about 37');
  await expect(tile(page, 'clients')).toContainText('now · peak 4,096 or more');
  // Open Table on the Active clients chart: capped slot shows "4,096 or more", exact slots show "about 25" / "about 37".
  const cliChart = page.getByTestId('mon-chart-clients');
  await cliChart.getByRole('button', { name: 'Table' }).click();
  await expect(cliChart.locator('.table-view tbody td.num', { hasText: '4,096 or more' })).toHaveCount(1);
  await expect(cliChart.locator('.table-view tbody td.num', { hasText: 'about 37' })).toHaveCount(1);
  await expect(page.getByTestId('mon-clients-note')).toContainText('Some counts are lower bounds (at least this many distinct clients)');
});

test('obs_041 stale active shows none in last 15 min, no_key shows reason, partial and 7d windowSeconds work, and loading does not shift tiles', async ({ page }) => {
  // Hold the first overview response briefly to verify no vertical layout shift in the signals row.
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  const stale = overview({
    signals: { clients: { available: true, masked: false, saturated: false, orMore: false, windowSeconds: 300, active: null, peak: 42, note: null } },
    series: {
      clients: Array.from({ length: 72 }, (_, i) => (i === 10 ? 42 : null)),
      clientsOrMore: Array.from({ length: 72 }, () => false),
    },
  });
  await signIn(page);
  await page.route('**/api/v1/health/overview**', async (route) => {
    await gate;
    return route.fulfill({ json: stale });
  });
  await page.goto('/#/health');
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('–');
  const beforeTop = await page.getByTestId('mon-signals').evaluate((el) => Math.round(el.getBoundingClientRect().top));
  release();
  await expect(tile(page, 'clients')).toContainText('none in last 15 min · peak about 42');
  await expect(tile(page, 'clients')).not.toContainText(/\bnow\b/);
  const afterTop = await page.getByTestId('mon-signals').evaluate((el) => Math.round(el.getBoundingClientRect().top));
  expect(afterTop).toBe(beforeTop);

  // no_key reason.
  await page.unrouteAll();
  const noKey = overview({
    signals: { clients: { available: false, masked: false, saturated: false, orMore: false, windowSeconds: 300, active: null, peak: null, note: coded('clients_not_recorded', 'server no key', { reason: 'no_key' }) } },
  });
  await mockOverview(page, answer(noKey));
  await page.goto('/#/health?range=1h');
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('–');
  await expect(tile(page, 'clients')).toContainText("Distinct clients aren't recorded: no privacy key is available");
  await expect(page.getByTestId('mon-clients-note')).toContainText("Distinct clients aren't recorded: no privacy key is available");

  // 7d range uses windowSeconds = 3600 ("per hour") and shows clients_partial note.
  await page.unrouteAll();
  const weekPartial = overview({
    range: '7d',
    signals: {
      clients: {
        available: true,
        masked: false,
        saturated: false,
        orMore: true,
        windowSeconds: 3600,
        active: 55,
        peak: 180,
        note: coded('clients_partial', 'server partial', { nodes: 1, of: 2 }),
      },
    },
    series: {
      clients: Array.from({ length: 168 }, (_, i) => (i === 167 ? 55 : 180)),
      clientsOrMore: Array.from({ length: 168 }, () => true),
    },
  });
  await mockOverview(page, answer(weekPartial));
  await page.goto('/#/health?range=7d');
  await expect(tile(page, 'clients').locator('.sv')).toHaveText('55 or more');
  await expect(tile(page, 'clients')).toContainText('Counts cover 1 of 2 nodes');
  await expect(page.getByTestId('mon-chart-clients')).toContainText('distinct devices per hour');
  await expect(page.getByTestId('mon-clients-note')).toContainText('Counts cover 1 of 2 nodes');
});

// ---- Summary only

test('obs_040 a summary shows the verdict, the signals and the changes, and says the rest is not there', async ({ page }) => {
  const at = Math.floor(Date.now() / 1000) - 300;
  const o = summary({
    level: 'degraded',
    headline: coded('servfail_rate', 'the server words', { pct: 6.2, total: 500 }),
    events: [event({ kind: 'config.applied', at, text: coded('config.applied', 'Configuration 42 applied from the web UI', { seq: 42, source: 'ui' }), node: 'beta' })],
  });
  await mockOverview(page, answer(o as unknown as Overview));
  await openHealth(page);
  await expect(page.getByTestId('mon-status')).toContainText('6.2% of the last 500 queries got SERVFAIL');
  await expect(page.locator('[data-testid^="mon-signal-"]')).toHaveCount(5);
  await expect(page.getByTestId('mon-summary-only')).toHaveText("Only a summary was returned: the charts and tables aren't available.");
  // A summary's event has no code: its English sentence shows as it is, marked English.
  await expect(page.getByTestId('mon-events')).toContainText('Configuration 42 applied from the web UI');
  await expect(page.getByTestId('mon-events').locator('[lang="en"]')).toHaveCount(1);
  await expect(page.getByTestId('mon-events').locator('[translate="no"]')).toHaveText('beta');
  for (const gone of ['mon-nodes', 'mon-upstreams', 'mon-checks', 'mon-unavailable']) await expect(page.getByTestId(gone)).toHaveCount(0);
  await expect(page.locator('figure.sc')).toHaveCount(0);
});

// ---- Words the page does not know

test('obs_040 api_012 a code the page does not know, and a reason without its parameters, show the server English as given, marked English', async ({ page }) => {
  const at = Math.floor(Date.now() / 1000) - 600;
  const o = overview({
    level: 'degraded',
    headline: coded('a_headline_from_a_newer_server', 'Newer words for the headline'),
    detail: [{ code: 'servfail_rate', text: 'Words of an older node, with no parameters' }, coded('upstream_down', 'Words with a state this page lacks', { upstream: 'quad-one', state: 'a_new_state' })],
    events: [event({ kind: 'a.new.kind', at, text: coded('a.new.kind', 'Words for a new kind of change', { node: 'beta' }), node: 'beta' })],
    checks: [{ key: 'a-new-check', level: 'info', href: '#/', value: coded('a_new_check_code', 'Words for a new check') }],
    signals: { clients: { available: false, masked: false, saturated: false, note: coded('a_new_note', 'Words for a new note') } },
  });
  await mockOverview(page, answer(o));
  await openHealth(page);
  const banner = page.getByTestId('mon-status');
  await expect(banner.locator('[lang="en"]', { hasText: 'Newer words for the headline' })).toHaveCount(1);
  await expect(banner.locator('[lang="en"]', { hasText: 'Words of an older node, with no parameters' })).toHaveCount(1);
  await expect(banner.locator('[lang="en"]', { hasText: 'Words with a state this page lacks' })).toHaveCount(1);
  await expect(page.getByTestId('mon-events').locator('[lang="en"]', { hasText: 'Words for a new kind of change' })).toHaveCount(1);
  await expect(page.getByTestId('mon-check-a-new-check').locator('[lang="en"]', { hasText: 'Words for a new check' })).toHaveCount(1);
  // The word of a check this page lacks is the key as given.
  await expect(page.getByTestId('mon-check-a-new-check')).toContainText('a-new-check');
  await expect(tile(page, 'clients').locator('[lang="en"]', { hasText: 'Words for a new note' })).toHaveCount(1);
  await expect(page.getByTestId('mon-clients-note').locator('[lang="en"]')).toHaveText('Words for a new note');
});

// ---- Keys

test('obs_040 two nodes with one name, and an upstream really named other beside the folded one, are all rows and no error', async ({ page }) => {
  const o = overview({
    nodes: [node({ id: 'n-1', name: 'pod', role: 'resolver', site: 'k8s', thisNode: true, observer: 'pod' }), node({ id: 'n-2', name: 'pod', role: 'resolver', site: 'k8s' })],
    upstreams: [upstream({ name: 'other', transport: 'udp' }), upstream({ name: 'other', folded: true, transport: 'other', answers: undefined, answersTotal: 90 })],
  });
  await mockOverview(page, answer(o));
  await openHealth(page);
  await expect(page.locator('[data-testid="mon-node-pod"]')).toHaveCount(2);
  await expect(page.getByTestId('mon-up-up:other')).toContainText('other');
  await expect(page.getByTestId('mon-up-folded')).toContainText('Quietest upstreams, summed');
  await expect(page.getByTestId('mon-up-note')).toContainText('1 is in the table only');
});

test('obs_040 more than four nodes: four coloured series and one grey, and the pods of a site in one', async ({ page }) => {
  const nodes = [
    node({ id: 'n-1', name: 'alpha', role: 'primary', thisNode: true }),
    node({ id: 'n-2', name: 'beta' }),
    node({ id: 'n-3', name: 'pod-1', role: 'resolver', site: 'k8s' }),
    node({ id: 'n-4', name: 'pod-2', role: 'resolver', site: 'k8s' }),
    node({ id: 'n-5', name: 'gamma' }),
    node({ id: 'n-6', name: 'delta' }),
    node({ id: 'n-7', name: 'epsilon' }),
  ];
  await mockOverview(page, answer(overview({ nodes })));
  await openHealth(page);
  const legend = page.getByTestId('mon-chart-answers').locator('.legend li');
  await expect(legend).toHaveCount(5);
  await expect(legend.nth(2)).toContainText('Resolver pods (k8s)');
  await expect(legend.nth(4)).toContainText('Other nodes');
  // A row's dot is the colour of the series its numbers are in.
  await expect(row(page, 'alpha').locator('.dot')).toHaveCSS('background-color', /.+/);
});

// ---- Refusals

test('obs_040 a refusal on the first load says so over an unknown verdict, and the next ask is the 30 s one', async ({ page }) => {
  await page.clock.install();
  const seen = await mockOverview(page, (_r, n) => (n === 1 ? { status: 503, json: problem(503, 'The overview took too long to work out') } : { json: overview() }));
  await signIn(page);
  await page.goto('/#/health');
  await expect(page.getByTestId('mon-error')).toContainText('The overview took too long to work out');
  await expect(page.getByTestId('mon-error')).toContainText('Try again in a moment');
  const banner = page.getByTestId('mon-status');
  await expect(banner).toContainText('Unknown');
  await expect(banner).toContainText("The overview can't be read right now");
  await expect(page.getByTestId('mon-nodes')).toHaveCount(0);
  await expect.poll(() => seen.length).toBe(1);
  // Not before 30 s: then the page reads the overview.
  await page.clock.pauseAt(Date.now() + 1000);
  await page.clock.runFor(20_000);
  expect(seen.length).toBe(1);
  await page.clock.runFor(12_000);
  await expect.poll(() => seen.length).toBe(2);
  await expect(banner).toContainText('Healthy');
  await expect(page.getByTestId('mon-error')).toHaveCount(0);
});

test('obs_040 a refusal after a good load keeps the last answer, and says since when after two in a row, not before', async ({ page }) => {
  await page.clock.install();
  const o = overview();
  const seen = await mockOverview(page, (_r, n) => (n === 1 ? { json: o } : { status: 503, json: problem(503, 'The overview took too long to work out') }));
  await signIn(page);
  await page.goto('/#/health');
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
  await page.clock.pauseAt(Date.now() + 1000);
  const asOf = page.getByTestId('mon-asof');
  await expect(asOf).toContainText(`As of ${clockEn(o.generatedUnixSeconds)} · refreshes every 30 s`);
  // One failed poll: nothing changes on screen.
  await page.clock.runFor(30_000);
  await expect.poll(() => seen.length).toBe(2);
  await expect(asOf).toContainText('As of');
  // A second in a row: the answer stays, and it reads "Stale since" in the warning tone.
  await page.clock.runFor(30_000);
  await expect.poll(() => seen.length).toBe(3);
  await expect(asOf).toContainText(`Stale since ${clockEn(o.generatedUnixSeconds)}`);
  await expect(asOf).toHaveClass(/stale/);
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  await expect(page.getByTestId('mon-error')).toHaveCount(0);
});

// ---- The range

test('obs_040 the range is in the address: six hours unless it says otherwise, and a click changes it', async ({ page }) => {
  const seen = await mockOverview(page, (r) => ({ json: overview({ range: r as '1h' | '6h' | '24h' | '7d' }) }));
  await openHealth(page, '#/health?range=2h');
  const seg = page.getByRole('group', { name: 'Time range' });
  await expect(seg.getByRole('button', { name: '6 h' })).toHaveAttribute('aria-pressed', 'true');
  expect(seen[0].range).toBe('6h');
  await seg.getByRole('button', { name: '24 h' }).click();
  await expect(page).toHaveURL(/#\/health\?range=24h$/);
  await expect(seg.getByRole('button', { name: '24 h' })).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(() => seen.map((s) => s.range)).toEqual(['6h', '24h']);
  await seg.getByRole('button', { name: '7 d' }).click();
  await expect(page.getByTestId('mon-status')).toBeVisible();
  await expect.poll(() => seen.map((s) => s.range)).toEqual(['6h', '24h', '7d']);
  // Back to a range just asked for: from memory, no request.
  await seg.getByRole('button', { name: '24 h' }).click();
  await expect(page).toHaveURL(/range=24h$/);
  await page.waitForTimeout(300);
  expect(seen.map((s) => s.range)).toEqual(['6h', '24h', '7d']);
});

// ---- What a screen reader is told

test('obs_040 the level is announced when it changes between two answers: three polls at one level say nothing, a change says it once', async ({ page }) => {
  await page.clock.install();
  const seen = await mockOverview(page, (_r, n) => ({
    json: n >= 4 ? overview({ level: 'degraded', headline: coded('rate_limited', 'the server words', { total: 1200 }) }) : overview(),
  }));
  await signIn(page);
  await page.goto('/#/health');
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
  const live = page.getByTestId('mon-live');
  await expect(live).toHaveAttribute('role', 'status');
  await expect(live).toHaveAttribute('aria-live', 'polite');
  await expect(live).toHaveText('');
  await live.evaluate((el) => {
    const w = window as unknown as { __liveTexts: string[] };
    w.__liveTexts = [];
    new MutationObserver(() => w.__liveTexts.push(el.textContent ?? '')).observe(el, { childList: true, characterData: true, subtree: true });
  });
  await page.clock.pauseAt(Date.now() + 1000);
  for (const n of [2, 3]) {
    await page.clock.runFor(30_000);
    await expect.poll(() => seen.length).toBe(n);
  }
  await expect(live).toHaveText('');
  expect(await page.evaluate(() => (window as unknown as { __liveTexts: string[] }).__liveTexts)).toEqual([]);
  // The level changes: said once.
  await page.clock.runFor(30_000);
  await expect.poll(() => seen.length).toBe(4);
  await expect(page.getByTestId('mon-status')).toContainText('Degraded');
  await expect(live).toHaveText('Service health: Degraded. 1,200 queries were rate-limited in the last 5 minutes');
  const after = await page.evaluate(() => (window as unknown as { __liveTexts: string[] }).__liveTexts);
  expect(new Set(after).size).toBe(1);
  // Two more polls at that level change nothing.
  for (const n of [5, 6]) {
    await page.clock.runFor(30_000);
    await expect.poll(() => seen.length).toBe(n);
  }
  expect(await page.evaluate(() => (window as unknown as { __liveTexts: string[] }).__liveTexts)).toEqual(after);
});

test('obs_040 every Look link is named by what it looks at, and the names of nodes and versions are not translated', async ({ page }) => {
  await mockOverview(page, answer(rich()));
  await openHealth(page);
  const looks = page.getByRole('link', { name: /^Look: / });
  expect(await looks.count()).toBeGreaterThanOrEqual(12);
  for (const a of await page.locator('a.look').all()) {
    await expect(a).toHaveText('Look');
    await expect(a).toHaveAttribute('aria-label', /^Look: .+/);
    expect(await a.getAttribute('href')).toMatch(/^#\//);
  }
  await expect(page.getByRole('link', { name: 'Look: Configuration 42 applied (web UI)' })).toHaveAttribute('href', '#/settings?tab=system');
  await expect(page.getByRole('link', { name: 'Look: Certificates: The certificate closest to expiry has 30 days left (cluster: 200)' })).toHaveAttribute('href', '#/settings?tab=system');
  // A name that stands alone is data.
  for (const name of ['alpha', 'beta', 'gamma', 'zeta', 'eta']) await expect(row(page, name).locator('strong')).toHaveAttribute('translate', 'no');
  await expect(row(page, 'alpha').locator('.ver .vn')).toHaveAttribute('translate', 'no');
  await expect(page.getByTestId('mon-up-up:quad-one').locator('strong')).toHaveAttribute('translate', 'no');
  await expect(page.getByTestId('mon-events').locator('li').first().locator('[translate="no"]')).toHaveCount(1);
  // The sentences of the changes and the checks of every known code.
  const events = page.getByTestId('mon-events');
  await events.getByRole('button', { name: /Show 5 more/ }).or(page.getByRole('button', { name: /Show 5 more/ })).click();
  for (const s of ['Build 0.9.1 started', 'Restarted after an unclean stop', 'Blocklists refreshed (1,250 blocked names)', 'Rollout of 1.2: promoted', 'Upstream quad-one is benched', 'Upstream quad-one is answering again']) {
    await expect(events).toContainText(s);
  }
  await expect(page.getByRole('button', { name: 'Show fewer' })).toHaveAttribute('aria-expanded', 'true');
});

// ---- Phone and dark

test('obs_040 on a phone and in the dark nothing scrolls sideways, and the lesser charts are folded away until asked for', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await mockOverview(page, answer(rich()));
  await openHealth(page);
  const over = () => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  // A resize is measured once the charts have drawn themselves again at the new width: an overflow that stays fails.
  const noOverflow = () => expect.poll(over, { timeout: 5000 }).toBeLessThanOrEqual(0);
  await noOverflow();
  const more = page.locator('details.more');
  await expect(more).not.toHaveAttribute('open', /.*/);
  await expect(more.locator('summary')).toHaveText('More charts: Latency, Active clients');
  await expect(page.getByTestId('mon-chart-latency')).toBeHidden();
  await more.locator('summary').click();
  await expect(page.getByTestId('mon-chart-latency')).toBeVisible();
  await noOverflow();
  // The same with the theme chosen in the web UI.
  await page.evaluate(() => (document.documentElement.dataset.theme = 'dark'));
  await noOverflow();
  await page.setViewportSize({ width: 360, height: 740 });
  await noOverflow();
  // Wider than a phone the two charts are always there, with no summary to open.
  await page.setViewportSize({ width: 1440, height: 1000 });
  await expect(more).toHaveAttribute('open', /.*/);
  await expect(more.locator('summary')).toBeHidden();
  await expect(page.getByTestId('mon-chart-latency')).toBeVisible();
  // Five tiles in a row, and the charts two by two.
  const tops = await page.locator('[data-testid^="mon-signal-"]').evaluateAll((els) => els.map((e) => Math.round(e.getBoundingClientRect().top)));
  expect(new Set(tops).size).toBe(1);
  const charts = await page.locator('.charts > .card, .charts .inner > .card').evaluateAll((els) => els.map((e) => Math.round(e.getBoundingClientRect().top)));
  expect(new Set(charts).size).toBe(2);
});

// ---- From the health icon

test('obs_040 the health icon opens the Service health page, and the page is neither on the wall nor in a display', async ({ page }) => {
  await mockOverview(page, answer(overview()));
  await signIn(page);
  await page.goto('/#/');
  await page.getByTestId('health-icon').click();
  const open = page.getByTestId('health-panel').getByRole('link', { name: 'Open Service health' });
  await expect(open).toHaveAttribute('href', '#/health');
  await open.click();
  await expect(page).toHaveURL(/#\/health$/);
  await expect(page.getByTestId('mon-status')).toBeVisible();
  await expect(page.getByTestId('health-panel')).toHaveCount(0);
  // The wall has no navigation and no such page: the address shows the wall.
  await page.goto('/#/wall');
  await expect(page.getByTestId('wall-area')).toBeVisible();
  await expect(page.getByTestId('mon-status')).toHaveCount(0);
});

// ---- The real one

test('obs_040 the page shows the real overview of a one-node server', async ({ page }) => {
  await signIn(page);
  await page.goto('/#/health');
  const banner = page.getByTestId('mon-status');
  await expect(banner).toHaveAttribute('data-level', /^(healthy|degraded|severe)$/, { timeout: 30_000 });
  await expect(banner).toContainText(/Healthy|Degraded|Severe/);
  await expect(page.locator('[data-testid^="mon-signal-"]')).toHaveCount(5);
  await expect(page.locator('[data-testid^="mon-node-"]')).toHaveCount(1);
  // REQ: OBS-041 — this assertion is conditional because the full Playwright suite runs ~9 minutes
  // on a shared server and cannot force a 5-minute client-slot close on demand: when this test
  // runs before the first 5-minute slot closes the tile shows "–" with its note; once a slot has
  // closed it shows a recorded count (exact, "about N", or "N or more"). Deterministic checks for
  // every tile and chart state live in the mocked and unit specs above.
  const clientsVal = tile(page, 'clients').locator('.sv');
  await expect(clientsVal).toHaveText(/^(–|(about )?[\d,]+( or more)?)$/);
  if (((await clientsVal.textContent()) ?? '').trim() === '–') {
    await expect(tile(page, 'clients')).toContainText(/Distinct clients (over time aren't recorded yet|aren't kept at query-log privacy level \d|aren't recorded: no privacy key is available)|none in last 15 min/);
  } else {
    await expect(tile(page, 'clients')).toContainText(/\bnow\b/);
  }
  await expect(page.getByTestId('mon-error')).toHaveCount(0);
  await expect(page.getByTestId('mon-asof')).toContainText('refreshes every 30 s');
});
