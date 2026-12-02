// REQ: OBS-040, OBS-045, API-012, API-005 (ADR-225) — what the Service health page shows while it waits, when it is not refreshed,
// and with what a server can put in a name; and how it can be read: the column labels of a row for a screen reader, the verdict
// kept while a range loads, a read that failed, the banner when the page is stale, the compact card of a signal that is not
// recorded, the folded charts of a phone and the tiles that open them, the rows under a longer language, the chart's tooltip and
// the line it draws at a gap, and the links that come from the server's data. The overview is mocked; the page's request count
// is in 12-health-poll-page.spec.ts. Expects the state 1-ui.spec.ts leaves (the admin), as 8-i18n-pages.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { failOnPageErrors } from './page-errors';
import { coded, event, node, overview, problem, rich, upstream, type Overview } from './health-fixtures';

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

type Reply = { status?: number; json?: unknown; delay?: number };
type Seen = { range: string }[];

/** Mocks the overview: `reply(range, n)` answers the n-th request, after `delay` ms if it says so. */
async function mock(page: Page, reply: (range: string, n: number) => Reply): Promise<Seen> {
  const seen: Seen = [];
  await page.route('**/api/v1/health/overview**', async (route) => {
    const range = new URL(route.request().url()).searchParams.get('range') ?? '';
    seen.push({ range });
    const r = reply(range, seen.length);
    if (r.delay) await new Promise((done) => setTimeout(done, r.delay));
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
const noOverflow = (page: Page) =>
  expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth), { timeout: 5000 }).toBeLessThanOrEqual(0);

// ---- Labels

test('obs_040 api_012 at desktop width a node row and an upstream row keep their column labels for a screen reader', async ({ page }) => {
  await mock(page, answer(overview()));
  await openHealth(page);
  const node1 = await row(page, 'alpha').ariaSnapshot();
  for (const word of ['Now', 'Lag', 'Version']) expect(node1, `a node row says ${word}`).toContain(word);
  const up = await page.getByTestId('mon-up-up:quad-one').ariaSnapshot();
  for (const word of ['Share', 'Success', 'p95']) expect(up, `an upstream row says ${word}`).toContain(word);
  // The words are there to be heard and not drawn twice: the column heads show them.
  const size = await row(page, 'alpha').locator('.mlabel').first().evaluate((e) => {
    const r = e.getBoundingClientRect();
    return [r.width, r.height, getComputedStyle(e).display];
  });
  expect(size[0]).toBeLessThanOrEqual(1);
  expect(size[1]).toBeLessThanOrEqual(1);
  expect(size[2]).not.toBe('none');
  // On a phone they are drawn, since the column heads are not.
  await page.setViewportSize({ width: 390, height: 844 });
  await expect.poll(() => row(page, 'alpha').locator('.mlabel').first().evaluate((e) => e.getBoundingClientRect().width)).toBeGreaterThan(8);
});

// ---- A page that is not refreshed

test('obs_040 after two reads that failed the verdict says it was not refreshed, and not before', async ({ page }) => {
  await page.clock.install();
  const o = overview();
  await mock(page, (_r, n) => (n === 1 ? { json: o } : { status: 503, json: problem(503, 'The overview took too long to work out') }));
  await signIn(page);
  await page.goto('/#/health');
  const banner = page.getByTestId('mon-status');
  await expect(banner).toContainText('Healthy');
  await expect(page.getByTestId('mon-stale')).toHaveCount(0);
  await page.clock.pauseAt(Date.now() + 1000);
  await page.clock.runFor(30_000);
  await expect(page.getByTestId('mon-asof')).toContainText('As of');
  await expect(page.getByTestId('mon-stale')).toHaveCount(0);
  await page.clock.runFor(30_000);
  await expect(page.getByTestId('mon-asof')).toContainText('Stale since');
  // The verdict itself carries it: inside the banner, next to the word Healthy.
  await expect(banner.getByTestId('mon-stale')).toContainText(`Not refreshed since ${clockEn(o.generatedUnixSeconds)}`);
  await expect(banner).toContainText('Healthy');
});

// ---- A range that is not held yet

test('obs_040 a range that is not held yet keeps the verdict and the signals on screen, and loads only its evidence', async ({ page }) => {
  const degraded = (range: '6h' | '24h') => overview({ range, level: 'degraded', headline: coded('rate_limited', 'the server words', { total: 1200 }) });
  await mock(page, (r) => (r === '24h' ? { json: degraded('24h'), delay: 1500 } : { json: degraded('6h') }));
  await openHealth(page);
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  const asOf = await page.getByTestId('mon-asof').textContent();
  await page.getByRole('group', { name: 'Time range' }).getByRole('button', { name: '24 h' }).click();
  // While the 24 h evidence loads: the verdict and the five signals are the newest answer's, as before; the evidence waits.
  const banner = page.getByTestId('mon-status');
  await expect(banner).toContainText('Degraded');
  await expect(banner).toContainText('1,200 queries were rate-limited in the last 5 minutes');
  await expect(banner).not.toContainText('Checking');
  await expect(tile(page, 'resolution')).toContainText('99.90%');
  await expect(tile(page, 'nodes')).toContainText('2 of 2');
  await expect(page.locator('.chart.wait')).toHaveCount(2);
  await expect(page.getByTestId('mon-nodes')).toHaveCount(0);
  expect(await page.getByTestId('mon-asof').textContent(), 'the header still says what the verdict is from').toBe(asOf);
  // Then the evidence of the range.
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  await expect(page.locator('.chart.wait')).toHaveCount(0);
});

test('obs_040 a read of a range that failed is said in its evidence, over the verdict that is still there', async ({ page }) => {
  await mock(page, (r) => (r === '24h' ? { status: 503, json: problem(503, 'The overview took too long to work out') } : { json: overview() }));
  await openHealth(page);
  await page.getByRole('group', { name: 'Time range' }).getByRole('button', { name: '24 h' }).click();
  await expect(page.getByTestId('mon-range-error')).toContainText('The overview took too long to work out');
  await expect(page.getByTestId('mon-error'), 'no first-load error: there is a verdict').toHaveCount(0);
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
  await expect(tile(page, 'resolution')).toContainText('99.90%');
  await expect(page.getByTestId('mon-nodes')).toHaveCount(0);
  // The range that is held is still there.
  await page.getByRole('group', { name: 'Time range' }).getByRole('button', { name: '6 h' }).click();
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  await expect(page.getByTestId('mon-range-error')).toHaveCount(0);
});

// ---- Signals that are not recorded, and the folded charts

test('obs_040 the card of a signal that is not recorded is compact, and says so where the chart would be', async ({ page }) => {
  await mock(page, answer(overview()));
  await openHealth(page);
  const card = page.getByTestId('mon-chart-clients');
  await expect(card).toContainText("Distinct clients over time aren't recorded yet");
  const [clients, latency] = await Promise.all([card.boundingBox(), page.getByTestId('mon-chart-latency').boundingBox()]);
  expect(clients?.height ?? 999).toBeLessThan(100);
  expect(latency?.height ?? 0).toBeGreaterThan(150);
  await expect(page.getByTestId('mon-chart-latency').getByRole('heading', { level: 3 })).toHaveText('Latency estimates, in ms');
});

test('obs_040 on a phone More charts says what is in it, has a chevron, and the tiles of its charts open it', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await mock(page, answer(overview()));
  await openHealth(page);
  const more = page.locator('details.more');
  await expect(more).not.toHaveAttribute('open', /.*/);
  const summaryEl = more.locator('summary');
  await expect(summaryEl).toHaveText('More charts: Latency, Active clients');
  const chevron = await summaryEl.evaluate((e) => {
    const s = getComputedStyle(e, '::before');
    return [s.content, s.display, parseFloat(s.width)];
  });
  expect(chevron[0]).not.toBe('none');
  expect(chevron[2]).toBeGreaterThan(3);
  await expect(page.getByTestId('mon-chart-latency')).toBeHidden();
  await tile(page, 'latency').click();
  await expect(more).toHaveAttribute('open', /.*/);
  await expect(page.getByTestId('mon-chart-latency')).toBeVisible();
  // Closed again, the other tile opens it as well.
  await summaryEl.click();
  await expect(more).not.toHaveAttribute('open', /.*/);
  await tile(page, 'clients').click();
  await expect(page.getByTestId('mon-chart-clients')).toBeVisible();
});

// ---- Longer languages, and what a server can put in a name

test('obs_040 api_012 under the pseudo-locale at 1440 px no cell of a row, a check or a change lies over another', async ({ page }) => {
  await mock(page, answer(rich()));
  await signIn(page);
  await page.goto('/?lang=en-XA#/health');
  await expect(page.locator('html')).toHaveAttribute('lang', 'en-XA');
  await expect(page.getByTestId('mon-status')).toBeVisible();
  await page.locator('button.more-events').click();
  await noOverflow(page);
  const overlaps = await page.evaluate(() => {
    const out: string[] = [];
    for (const el of document.querySelectorAll('.rows > li.row, .checks > li, .events > li')) {
      const kids = [...el.children].map((c) => ({ c: c as HTMLElement, r: c.getBoundingClientRect() })).filter((x) => x.r.width > 0 && x.r.height > 0);
      for (let i = 0; i < kids.length; i++) {
        for (let j = i + 1; j < kids.length; j++) {
          const a = kids[i].r;
          const b = kids[j].r;
          const x = Math.min(a.right, b.right) - Math.max(a.left, b.left);
          const y = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
          if (x > 1 && y > 1) out.push(`${el.className}: ${kids[i].c.className} over ${kids[j].c.className}`);
        }
      }
    }
    return out;
  });
  expect(overlaps).toEqual([]);
});

const IMG = '<img src=x onerror=alert(1)>';
const LONG = 'w'.repeat(300);
const BIDI = '\u202eevil.example';

function oddNames(): Overview {
  const at = Math.floor(Date.now() / 1000) - 600;
  return overview({
    level: 'degraded',
    headline: coded('list_failing', 'x', { list: IMG }),
    detail: [coded('cluster_pinned', 'x', { version: '1', since: 'now', by: BIDI, reason: LONG }), coded('upstream_down', 'x', { upstream: LONG, state: 'open', node: IMG })],
    maintenance: [{ by: BIDI, node: IMG, reason: LONG, secondsLeft: 60, since: new Date(at * 1000).toISOString(), until: new Date((at + 3600) * 1000).toISOString() }],
    nodes: [node({ id: 'n-a', name: 'alpha', role: 'primary', thisNode: true }), node({ id: 'n-i', name: IMG }), node({ id: 'n-l', name: LONG }), node({ id: 'n-b', name: BIDI })],
    upstreams: [upstream({ name: IMG }), upstream({ name: LONG }), upstream({ name: BIDI })],
    events: [
      event({ kind: 'upstream.breaker', at, text: coded('upstream.breaker', 'x', { upstream: IMG, state: 'open' }), node: IMG }),
      event({ kind: 'note', at: at + 60, text: coded('note', `${LONG} ${IMG}`), node: LONG }),
      event({ kind: 'note', at: at + 120, text: coded('note', `${BIDI} after`), node: BIDI }),
    ],
    checks: [{ key: 'clocks', level: 'info', href: '#/cluster', value: coded('clock_offset', 'x', { offsetMs: 5, node: LONG }) }],
    missing: [{ node: IMG, reason: 'timeout' }],
  });
}

test('obs_040 api_012 a name with markup, 300 characters or a bidi control is text: no element, no script, no overflow, no reordering', async ({ page }) => {
  const dialogs: string[] = [];
  page.on('dialog', (d) => {
    dialogs.push(d.message());
    void d.dismiss();
  });
  await page.setViewportSize({ width: 360, height: 740 });
  await mock(page, answer(oddNames()));
  await openHealth(page);
  const root = page.getByTestId('service-health');
  await expect(root.locator('img')).toHaveCount(0);
  await expect(root).toContainText(IMG);
  await expect(root).toContainText(LONG);
  await noOverflow(page);
  const text = (await root.textContent()) ?? '';
  expect(text, 'no control that reorders text reaches the page').not.toMatch(/[\u202a-\u202e\u2066-\u2069\u200e\u200f\u061c]/);
  expect(text).toContain('evil.example');
  await page.setViewportSize({ width: 1440, height: 1000 });
  await noOverflow(page);
  await expect(root.locator('img')).toHaveCount(0);
  expect(dialogs, 'no script ran').toEqual([]);
});

// ---- The chart

test('obs_040 a tooltip over a bucket where no node has data says so, and has no total of nothing', async ({ page }) => {
  const q = (base: number) => Array.from({ length: 72 }, (_, i) => (i >= 30 && i <= 45 ? null : base + (i % 5)));
  await mock(page, answer(overview({ nodes: [node({ id: 'n-a', name: 'alpha', role: 'primary', thisNode: true, qps: q(11) }), node({ id: 'n-b', name: 'beta', qps: q(7) })] })));
  await openHealth(page);
  const plot = page.getByTestId('mon-chart-answers').locator('.u-over');
  const box = await plot.boundingBox();
  expect(box).not.toBeNull();
  const at = async (i: number) => {
    const x = (box?.x ?? 0) + ((box?.width ?? 0) * i) / 70;
    await page.mouse.move(x - 3, (box?.y ?? 0) + 20);
    await page.mouse.move(x, (box?.y ?? 0) + 20);
  };
  const tip = page.getByTestId('mon-chart-answers').locator('.tip');
  await at(10);
  await expect(tip).toContainText('Total');
  await at(38);
  await expect(tip).toContainText('no data');
  await expect(tip).not.toContainText('Total');
});

test('obs_040 a series with a gap is drawn with a gap: no line over the buckets with no data', async ({ page }) => {
  const p95 = Array.from({ length: 72 }, (_, i) => (i >= 30 && i <= 45 ? null : 25));
  await mock(page, answer(overview({ series: { p95Ms: p95 } })));
  await openHealth(page);
  await expect(page.getByTestId('mon-chart-latency').locator('canvas')).toBeVisible();
  await page.waitForTimeout(300);
  const colour = await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--seq-2').trim());
  const hits = await page.evaluate(
    ({ n, hex }) => {
      const card = document.querySelector('[data-testid="mon-chart-latency"]') as HTMLElement;
      const canvas = card.querySelector('canvas') as HTMLCanvasElement;
      const over = card.querySelector('.u-over') as HTMLElement;
      const cr = canvas.getBoundingClientRect();
      const or = over.getBoundingClientRect();
      const k = canvas.width / cr.width;
      const ctx = canvas.getContext('2d') as CanvasRenderingContext2D;
      const want = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
      const drawn = (idx: number) => {
        const x = Math.round((or.left - cr.left + (or.width * idx) / (n - 1)) * k);
        const data = ctx.getImageData(x, Math.round((or.top - cr.top) * k), 1, Math.round(or.height * k)).data;
        for (let i = 0; i < data.length; i += 4) if (data[i + 3] > 60 && Math.abs(data[i] - want[0]) + Math.abs(data[i + 1] - want[1]) + Math.abs(data[i + 2] - want[2]) < 60) return true;
        return false;
      };
      const count = (a: number, b: number) => {
        let c = 0;
        for (let i = a; i <= b; i++) if (drawn(i)) c++;
        return c;
      };
      return { before: count(3, 27), gap: count(33, 42), after: count(49, 67) };
    },
    { n: 71, hex: colour },
  );
  expect(hits.before, 'the line is drawn before the gap').toBeGreaterThanOrEqual(20);
  expect(hits.after, 'and after it').toBeGreaterThanOrEqual(15);
  expect(hits.gap, 'and not over it').toBe(0);
});

// ---- Links from the server's data

test('obs_040 a link in a change or a check is a link only when it is a page of the app, and the markers follow the same rule', async ({ page }) => {
  const now = Math.floor(Date.now() / 1000);
  // 25 minutes apart: on the chart each marker is a button of its own, a few pixels from the next.
  const ev = (i: number, href: string, text: string) => event({ kind: 'a.kind', at: now - i * 1500, text: coded('a.kind', text), node: 'alpha', href });
  const o = overview({
    events: [
      ev(7, '#/nope', 'Link to no page'),
      ev(6, '#/queries', 'Link to the log'),
      ev(5, '#/queries?status=rate_limited', 'Link with a query'),
      ev(4, '#/settings/extra', 'Link with a segment'),
      ev(3, '#/display?code=x', 'Link to the display'),
      ev(2, '#/queries#frag', 'Link with a fragment'),
      ev(1, '#/health', 'Link to this page'),
    ],
    checks: [
      { key: 'alerts', level: 'info', href: '#/nope', value: coded('alerts', 'x', { firing: 0, failing: 0, destinations: 1 }) },
      { key: 'listeners', level: 'info', href: '#/alerts', value: coded('listeners', 'x', { failing: 0, probes: 3 }) },
    ],
  });
  await mock(page, answer(o));
  await openHealth(page);
  const links = page.getByTestId('mon-events').locator('a.look');
  await expect(links).toHaveCount(3);
  // In the order the server sends them.
  await expect(links.nth(0)).toHaveAttribute('href', '#/queries');
  await expect(links.nth(1)).toHaveAttribute('href', '#/queries?status=rate_limited');
  await expect(links.nth(2)).toHaveAttribute('href', '#/health');
  // The sentences of the others are there, as text.
  for (const t of ['Link to no page', 'Link with a segment', 'Link to the display', 'Link with a fragment']) await expect(page.getByTestId('mon-events')).toContainText(t);
  await expect(page.getByTestId('mon-checks').locator('a.look')).toHaveCount(1);
  await expect(page.getByTestId('mon-checks').locator('a.look')).toHaveAttribute('href', '#/alerts');
  // A marker on a chart goes to a page of the app and to nothing else.
  await page.getByTestId('mon-chart-answers').getByRole('button', { name: /Link to no page/ }).first().click();
  await expect(page).toHaveURL(/#\/health$/);
  await page.getByTestId('mon-chart-answers').getByRole('button', { name: /Link to the display/ }).first().click();
  await expect(page).toHaveURL(/#\/health$/);
  await page.getByTestId('mon-chart-answers').getByRole('button', { name: /Link to the log/ }).first().click();
  await expect(page).toHaveURL(/#\/queries$/);
});

test('obs_040 the health panel of the sidebar links only to pages of the app', async ({ page }) => {
  await page.route('**/api/v1/system/health', (route) =>
    route.fulfill({
      json: {
        level: 'degraded',
        checkedAt: '2026-10-08T12:00:00.000Z',
        reasons: [
          { level: 'degraded', code: 'x_one', summary: 'a reason with a link to no page', link: '#/nope' },
          { level: 'degraded', code: 'x_two', summary: 'a reason with a link to a page', link: '#/upstreams' },
        ],
      },
    }),
  );
  await signIn(page);
  await page.goto('/#/');
  await page.reload();
  await page.getByTestId('health-icon').click();
  const panel = page.getByTestId('health-panel');
  await expect(panel).toContainText('a reason with a link to no page');
  await expect(panel.getByRole('link', { name: 'Look' })).toHaveCount(1);
  await expect(panel.getByRole('link', { name: 'Look' })).toHaveAttribute('href', '#/upstreams');
});
