// REQ: API-003, API-005 — the UI end to end against a real server: first-run setup, the
// dashboard, the query log and "Why?", explain, tokens, users and roles, sign-out/in, and a
// phone-width layout, and the masked-client-IP banner. Any CSP violation or page error fails the suite.
import { expect, test, type Page, type Route } from '@playwright/test';
import { createHmac } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { query } from './dns';
import { plainHttpPage } from '../../src/lib/plainHttp';
import { isMac, listsMac, normMac, sameIp } from '../../src/lib/macKeys';
import { FrameHub, Loop, PANEL_MIN, Particles, Ticker, chooseLayout, dotBudget, lerpBoxes, motionAllowed, parseEvery, parseLayout, parsePanels, screenClass, screenClassStable, type Box } from '../../src/lib/wall';

test.describe.configure({ mode: 'serial' });

const ADMIN = { user: 'admin', pass: 'correct horse battery' };
const VIEWER = { user: 'viewer1', pass: 'another long password' };

let page: Page;
const problems: string[] = [];
// A refusal the running test expects (the server answering a dry run with 4xx), matched when the
// console message arrives: the message can come after the page shows the refusal, so removing it
// from `problems` afterwards races. Null (every other test, and outside such a stretch): strict.
let expectedRefusal: RegExp | null = null;

test.beforeAll(async ({ browser }) => {
  page = await browser.newPage();
  page.on('pageerror', (e) => problems.push(`page error: ${e.message}`));
  page.on('console', (m) => {
    if (m.type() !== 'error' || /status of 40[13]/.test(m.text())) return;
    if (expectedRefusal?.test(m.text())) return;
    problems.push(`console: ${m.text()}`);
  });
});

test.afterEach(() => {
  expect(problems, 'no page errors or CSP violations').toEqual([]);
});

test.afterAll(async () => {
  await page.close();
});

async function signIn(user: string, pass: string) {
  await expect(page.getByRole('heading', { level: 1, name: 'Sign in', exact: true })).toBeVisible();
  await page.getByLabel('Username', { exact: true }).fill(user);
  await page.getByLabel('Password', { exact: true }).fill(pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
}

// REQ: API-005 (ADR-157) — the dashboard's top lists are plain sections, found by their heading.
const listOf = (title: string) => page.locator('section').filter({ has: page.getByRole('heading', { name: new RegExp(`^${title}`) }) });

test('first run: the setup token creates the admin', async () => {
  await page.goto('/');
  const welcome = page.getByRole('heading', { name: 'Welcome to Wayline' });
  const signInHeading = page.getByRole('heading', { name: 'Sign in', exact: true });
  await expect(welcome.or(signInHeading)).toBeVisible();
  if (await signInHeading.isVisible()) {
    // A CI retry: the first attempt created the admin and then timed out (a stalled runner).
    // Sign in as that admin so the serial suite doesn't fail in a cascade.
    await signIn(ADMIN.user, ADMIN.pass);
    await expect(page.getByRole('heading', { name: 'Dashboard' })).toBeVisible({ timeout: 30_000 });
    return;
  }
  const token = readFileSync(resolve(import.meta.dirname, '../../.e2e/data/setup-token'), 'utf8').trim();
  await page.getByLabel('Setup token').fill(token);
  await page.getByLabel('Admin username').fill(ADMIN.user);
  await page.getByLabel('Password (at least 10 characters)').fill(ADMIN.pass);
  await page.getByLabel('Repeat password').fill(ADMIN.pass);
  await page.getByRole('button', { name: 'Create admin and sign in' }).click();
  // Creating the admin hashes its password (Argon2) and loads the dashboard for the first time.
  await expect(page.getByRole('heading', { name: 'Dashboard' })).toBeVisible({ timeout: 30_000 });
});

test('dashboard shows traffic and top blocked names', async () => {
  // The blocklist compiles in the background after start (DNS never waits for it).
  await expect
    .poll(async () => (await (await page.request.get('/api/v1/system/info')).json()).filterSnapshot ?? null, {
      timeout: 30_000,
    })
    .not.toBeNull();
  for (let i = 0; i < 5; i++) expect(await query('ads.e2e.test')).toBe(0);
  for (let i = 0; i < 3; i++) expect(await query('nas.e2e.test')).toBe(0);
  await expect(async () => {
    await page.reload();
    await expect(page.getByRole('link', { name: 'ads.e2e.test', exact: true }).first()).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  // One chart: totals and blocked by default, the status split a click away.
  const chart = page.getByTestId('dashboard-chart');
  await expect(chart.getByRole('figure', { name: 'Queries', exact: true })).toBeVisible();
  await chart.getByRole('button', { name: 'Status', exact: true }).click();
  await expect(chart.getByRole('figure', { name: 'Queries by status' })).toBeVisible();
  // Every chart has a table view.
  await page.getByRole('button', { name: 'Table' }).first().click();
  await expect(page.locator('.table-view table').first()).toBeVisible();
  await page.getByRole('button', { name: 'Chart', exact: true }).click();
  // The technical parts are in the Advanced view only (owner, 2026-10-09): two sections, and two
  // more views of the chart.
  // (Headings may carry "(this hour)" and a help button after the title.)
  const heading = (h: string) => page.getByRole('heading', { name: new RegExp(`^${h}( |$)`) });
  const advancedOnly = ['Where time goes', 'Upstreams'];
  const upstreamView = chart.getByRole('button', { name: 'Upstream', exact: true });
  for (const h of advancedOnly) await expect(heading(h)).toHaveCount(0);
  await expect(upstreamView).toHaveCount(0);
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  for (const h of advancedOnly) await expect(heading(h)).toBeVisible();
  await expect(upstreamView).toBeVisible();
  // "Where time goes": each path explains itself on hover (and keyboard focus).
  const local = page.getByRole('button', { name: 'local/udp' });
  await local.hover();
  await expect(page.getByRole('tooltip').filter({ hasText: 'names on your network' })).toBeVisible();
  await expect(local).toHaveAccessibleDescription(/names on your network.*UDP/);
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await expect(heading('Upstreams')).toHaveCount(0);
});

// REQ: API-005 (ADR-157) — the previous dashboard is one address away: `#/?view=legacy` shows it
// and the choice is remembered in this browser; `#/?view=new` (its quiet link) goes back. Nothing
// else in the UI points at it.
test('api_005 the previous dashboard is reachable and remembered', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  await expect(page.getByTestId('dashboard-chart')).toBeVisible();
  await expect(page.getByTestId('dashboard-new-link')).toHaveCount(0);
  await page.goto('/#/?view=legacy');
  // The old page: its own chart card, no new chart.
  await expect(page.getByRole('heading', { name: 'Queries by status' })).toBeVisible();
  await expect(page.getByTestId('dashboard-chart')).toHaveCount(0);
  // Remembered: away and back without the parameter.
  await page.goto('/#/queries');
  await page.goto('/#/');
  await expect(page.getByRole('heading', { name: 'Queries by status' })).toBeVisible();
  // And back to the new one.
  await page.getByTestId('dashboard-new-link').click();
  await expect(page.getByTestId('dashboard-chart')).toBeVisible();
  await page.goto('/#/queries');
  await page.goto('/#/');
  await expect(page.getByTestId('dashboard-chart')).toBeVisible();
});

// REQ: OBS-026 — the traffic map: the real queries above (ads.e2e.test blocked, nas.e2e.test
// answered), then stubbed top lists that fold into one service and grow between refreshes.
test('obs_026 traffic map', async () => {
  await page.goto('/#/traffic');
  await expect(page.getByRole('heading', { name: /^Traffic map/ })).toBeVisible();
  const escapeRe = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const tile = (label: string) => page.getByRole('link', { name: new RegExp(`^${escapeRe(label)}, `) });
  await page.getByRole('button', { name: 'Names', exact: true }).click();
  await expect(tile('ads.e2e.test, blocked')).toBeVisible({ timeout: 10_000 });
  await expect(tile('nas.e2e.test, allowed')).toBeVisible();
  // The domains list counts blocked queries too: a name that was only blocked isn't also blue.
  await expect(tile('ads.e2e.test, allowed')).toHaveCount(0);
  await page.getByRole('button', { name: 'Sites', exact: true }).click();
  await tile('e2e.test, allowed').hover();
  await expect(page.locator('.details')).toContainText('nas.e2e.test');
  await page.getByRole('button', { name: 'Blocked', exact: true }).click();
  await expect(tile('e2e.test, allowed')).toHaveCount(0);
  await expect(tile('e2e.test, blocked')).toBeVisible();
  await page.getByRole('button', { name: 'All', exact: true }).click();

  // Stubbed: YouTube's names make one tile in Services, and its growth (30 a refresh) is marked.
  let calls = 0;
  await page.route('**/api/v1/stats/top?*', (route) => {
    const blocked = new URL(route.request().url()).searchParams.get('kind') === 'blocked';
    if (!blocked) calls++;
    const grow = 30 * calls;
    const item = (key: string, count: number) => ({ key, count, errorBound: 0 });
    route.fulfill({
      json: {
        items: blocked
          ? [item('ads.tracker.example', 40)]
          : [item('www.youtube.com', 100 + grow), item('i.ytimg.com', 50), item('ads.tracker.example', 40), item('github.com', 20)],
      },
    });
  });
  await page.getByRole('button', { name: 'Services', exact: true }).click();
  await page.reload();
  const youtube = tile('YouTube, allowed');
  await youtube.hover();
  await expect(page.locator('.details')).toContainText('www.youtube.com');
  await expect(page.locator('.details')).toContainText('i.ytimg.com');
  await expect(tile('github.com, allowed')).toBeVisible();
  await expect(tile('tracker.example, blocked')).toHaveAccessibleName(/40 queries/);
  await expect(tile('tracker.example, allowed')).toHaveCount(0);
  // From the second refresh (5 s) on, YouTube is growing.
  await expect(youtube).toHaveClass(/hot/, { timeout: 12_000 });
  await expect(youtube).toContainText('+30');
  await youtube.click();
  await expect(page).toHaveURL(/#\/queries\?name=youtube\.com&match=suffix/);
  await page.unroute('**/api/v1/stats/top?*');
});

test('query log finds the blocked query and explains it', async () => {
  await page.goto('/#/queries?name=ads.e2e.test');
  await expect(async () => {
    await page.reload();
    await expect(page.locator('table.log tbody tr').first()).toContainText('blocked', { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(page.locator('table.log tbody tr').first()).toContainText('e2e-block');
  await page.getByRole('button', { name: 'Explain & rule' }).first().click();
  const drawer = page.getByRole('dialog');
  await expect(drawer).toContainText('e2e-block');
  await expect(drawer).toContainText('★');
  await page.keyboard.press('Escape');
  await expect(drawer).toBeHidden();
  // Status chips filter, and the filter lands in the URL.
  await page.goto('/#/queries');
  await page.getByRole('button', { name: 'local', exact: true }).click();
  await expect(page).toHaveURL(/status=local/);
  await expect(async () => {
    await page.reload();
    await expect(page.locator('table.log tbody tr').first()).toContainText('nas.e2e.test', { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
});

// REQ: OBS-017 — /metrics in OpenMetrics carries an exemplar per latency bucket; its trace ID
// opens that query in the log.
test('obs_017 an exemplar opens its query in the log', async () => {
  expect(await query('nas.e2e.test')).toBe(0);
  let trace = '';
  await expect(async () => {
    const r = await fetch('http://127.0.0.1:19154/metrics', { headers: { accept: 'application/openmetrics-text;version=1.0.0' } });
    expect(r.headers.get('content-type')).toContain('application/openmetrics-text');
    const text = await r.text();
    expect(text.endsWith('# EOF\n')).toBe(true);
    const m = text.match(/wayline_query_duration_seconds_bucket\{path="local",le="[^"]+"\} \d+ # \{trace_id="([0-9a-f]{32})"\}/);
    expect(m).not.toBeNull();
    trace = m?.[1] ?? '';
  }).toPass({ timeout: 15_000 });
  await page.goto(`/#/queries?trace=${trace}`);
  await expect(page.getByTestId('trace-filter')).toContainText(trace);
  await expect(async () => {
    await page.reload();
    await expect(page.locator('table.log tbody tr')).toHaveCount(1, { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(page.locator('table.log tbody tr').first()).toContainText('nas.e2e.test');
  await page.getByRole('button', { name: 'Show all queries' }).click();
  await expect(page).not.toHaveURL(/trace=/);
});

test('live view streams new queries', async () => {
  await page.goto('/#/queries?status=blocked');
  await page.getByLabel('Live').check();
  await expect(page.locator('.live-toggle .badge')).toHaveText('streaming');
  await expect(page.locator('table.log tbody tr')).toHaveCount(0);
  await expect(async () => {
    expect(await query('live.ads.e2e.test')).toBe(0);
    await expect(page.locator('table.log tbody tr').first()).toContainText('live.ads.e2e.test', { timeout: 1500 });
  }).toPass({ timeout: 15_000 });
  // Server-side filter: a local answer doesn't match status=blocked.
  expect(await query('nas.e2e.test')).toBe(0);
  await page.waitForTimeout(800);
  await expect(page.locator('table.log tbody tr', { hasText: 'nas.e2e.test' })).toHaveCount(0);
  await page.getByLabel('Live').uncheck();
});

// REQ: OBS-008 — Live starts empty: a page of the query log that was still loading when Live was
// switched on doesn't land in it afterwards (it did, on a slow machine: old rows in a live view).
test('obs_008 a late query-log answer does not fill the live view', async () => {
  await page.goto('/#/rules');
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  // Only the page loads (`/queries?...`), not the stream (`/queries/stream`). One RegExp object:
  // `unroute` finds the route by identity.
  const pageLoads = /\/api\/v1\/queries\?/;
  await page.route(pageLoads, async (route) => {
    await gate;
    await route.continue();
  });
  try {
    await page.goto('/#/queries?status=blocked');
    await page.getByLabel('Live').check();
    await expect(page.locator('.live-toggle .badge')).toHaveText('streaming');
    release(); // the older answer arrives now: blocked queries from earlier tests are in it
    await page.waitForTimeout(1000);
    await expect(page.locator('table.log tbody tr')).toHaveCount(0);
  } finally {
    release();
    await page.unroute(pageLoads);
    await page.getByLabel('Live').uncheck();
  }
});

test('explain page', async () => {
  await page.goto('/#/explain?name=nas.e2e.test&client=127.0.0.1');
  await expect(page.locator('.explain')).toContainText('local');
  await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ads.e2e.test');
  await page.getByRole('button', { name: 'Explain' }).click();
  await expect(page.locator('.explain')).toContainText('blocked');
});

test('the menu links to the project on GitHub and its site', async () => {
  await page.goto('/#/');
  const brand = page.locator('nav.side a.brand');
  await expect(brand).toHaveAttribute('href', 'https://github.com/miguellzzz72-source/wayline');
  await expect(brand).toHaveAttribute('target', '_blank');
  const gh = page.getByRole('link', { name: 'Wayline on GitHub' });
  await expect(gh).toHaveAttribute('href', 'https://github.com/miguellzzz72-source/wayline');
  await expect(gh).toHaveAttribute('target', '_blank');
  await expect(page.getByRole('link', { name: 'Project site and guides' })).toHaveAttribute(
    'href',
    'https://miguellzzz72-source.github.io/wayline/',
  );
});

// REQ: OBS-015 — the health icon sits left of the project links; its shape and the panel follow
// the level; on phones a dot on the menu button says something's wrong.
test('obs_015 health icon, its reasons, and the phone dot', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  const icon = page.getByTestId('health-icon');
  await expect(icon).toBeVisible();
  await expect(icon).toHaveAttribute('data-level', /^(healthy|degraded|severe)$/);
  const [h, gh] = [await icon.boundingBox(), await page.getByRole('link', { name: 'Wayline on GitHub' }).boundingBox()];
  expect(h!.x).toBeLessThan(gh!.x);
  await page.route('**/api/v1/system/health', (route) =>
    route.fulfill({
      json: {
        level: 'severe',
        checkedAt: '2026-10-08T12:00:00.000Z',
        reasons: [
          { level: 'severe', code: 'upstream_group_down', summary: 'no upstream in group default is answering (quad9, cloudflare)', node: 'home-pi', link: '#/upstreams' },
          { level: 'degraded', code: 'rate_limited', summary: '12 queries were rate-limited in the last 5 minutes', link: '#/queries?status=rate_limited' },
        ],
      },
    }),
  );
  await page.reload();
  await expect(icon).toHaveAttribute('data-level', 'severe');
  await icon.click();
  const panel = page.getByTestId('health-panel');
  await expect(panel).toContainText('Severe');
  await expect(panel).toContainText('home-pi');
  await expect(panel).toContainText('rate-limited');
  await panel.getByRole('link', { name: 'Look' }).first().click();
  await expect(page).toHaveURL(/#\/upstreams/);
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByTestId('menu-health-dot')).toBeVisible();
  await page.unroute('**/api/v1/system/health');
  await page.setViewportSize({ width: 1280, height: 800 });
});

// REQ: OBS-004 (ADR-159, ADR-160) — a top client's bar is split by how its queries were answered
// (a device a peer on an older build reported has none), and the top lists follow the range: they
// ask for it and say which hours they cover, except for one group's lists, which are this hour's.
test('obs_004 top clients split by status; the top lists follow the range', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.route('**/api/v1/stats/top?*', (route) => {
    if (new URL(route.request().url()).searchParams.get('kind') !== 'clients') return route.fallback();
    return route.fulfill({
      json: {
        items: [
          { key: '10.9.9.9', name: 'Kitchen TV', count: 100, errorBound: 0, byStatus: { blocked: 60, cached: 25, forwarded: 10 } },
          { key: '10.9.9.8', count: 40, errorBound: 0 },
        ],
      },
    });
  });
  const clientsFrom24h = page.waitForRequest((r) => /stats\/top\?/.test(r.url()) && r.url().includes('kind=clients') && r.url().includes('from=-24h'));
  await page.goto('/#/');
  await page.reload();
  await clientsFrom24h;
  const clients = listOf('Top clients');
  await expect(clients.getByTestId('clients-legend')).toBeVisible();
  const split = clients.getByTestId('client-split');
  await expect(split).toHaveCount(1);
  await expect(split).toHaveAccessibleName('60 blocked · 25 cached · 10 forwarded · 5 other');
  // Tapping the count shows the numbers.
  await clients.getByRole('button', { name: /^Details for Kitchen TV/ }).click();
  await expect(clients.locator('.how')).toContainText('blocked');
  await expect(clients.locator('.how')).toContainText('60');
  // The headings say which hours they cover: the range, or this hour for one group.
  await expect(listOf('Top domains')).toContainText('last 24 h');
  await page.getByRole('button', { name: '15 min', exact: true }).click();
  await expect(listOf('Top domains')).toContainText(/since \d/);
  const groupOnly = page.waitForRequest((r) => /stats\/top\?/.test(r.url()) && r.url().includes('kind=blocked') && r.url().includes('group=lab') && !r.url().includes('from='));
  await page.getByLabel('Group').selectOption('lab');
  await groupOnly;
  await expect(listOf('Top domains')).toContainText('this hour');
  await page.getByLabel('Group').selectOption('');
  await page.unroute('**/api/v1/stats/top?*');
});

// T6.8 — a chart's legend sits above the plot and wraps; its values change on hover ("total"
// becomes a time, the range's sums one bucket's counts). Each keeps its width, so on a narrow
// screen the legend doesn't rewrap and move the plot under the cursor.
test('chart legend keeps its place while hovering', async () => {
  // This legend is the shared Chart's (the previous dashboard, the Cache page); the new
  // dashboard's chart has a legend of its own that doesn't change on hover (ADR-157).
  await page.goto('/#/?view=legacy');
  const card = page.locator('section.card.chart', { hasText: 'Queries by status' });
  const over = card.locator('.u-over');
  const layout = () =>
    card.evaluate((c) => {
      const top = c.getBoundingClientRect().top;
      const items = [...c.querySelectorAll('.u-legend tr')].map((t) => Math.round(t.getBoundingClientRect().width));
      return `${items.join(',')} plot at ${Math.round(c.querySelector('.u-over')!.getBoundingClientRect().top - top)}`;
    });
  for (const width of [340, 360, 390, 420]) {
    await page.setViewportSize({ width, height: 844 });
    // A new width (and every refresh) rebuilds the chart: measure once it has settled, and
    // again if a rebuild lands mid-check.
    await expect(async () => {
      await over.scrollIntoViewIfNeeded();
      await page.mouse.move(0, 0);
      const rest = await layout();
      const box = (await over.boundingBox())!;
      for (const f of [0.1, 0.5, 0.9]) {
        await page.mouse.move(box.x + box.width * f, box.y + box.height / 2);
        expect(await layout(), `${width}px wide, hovering at ${f}`).toBe(rest);
      }
    }).toPass({ timeout: 15_000 });
  }
  await page.mouse.move(0, 0);
  await page.setViewportSize({ width: 1280, height: 800 });
  // The choice of the previous dashboard is remembered: put the new one back for the tests after.
  await page.goto('/#/?view=new');
  await expect(page.getByTestId('dashboard-chart')).toBeVisible();
});

// REQ: OBS-016 — the dashboard's Service level card (Advanced view only): the server's
// objectives (a few local answers make them "on track"), then a stubbed outage that burns the
// availability budget fast.
test('obs_016 service level card', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  for (let i = 0; i < 5; i++) await query(`slo${i}.localhost`).catch(() => 0);
  await page.goto('/#/');
  const card = page.getByTestId('slo-card');
  await expect(page.getByRole('heading', { name: 'Dashboard' })).toBeVisible();
  await expect(card).toHaveCount(0);
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await expect(card).toContainText('Service level');
  await expect(card).toContainText('last 30 days');
  await expect(card.getByTestId('slo-availability')).toContainText('Answers that work');
  await expect(card.getByTestId('slo-latency')).toContainText('answers sent within 250 ms');
  const burns = (rates: number[]) =>
    ['5m', '30m', '1h', '6h', '3d'].map((window, i) => ({ window, rate: rates[i], total: 10000, bad: Math.round(rates[i] * 10) }));
  await page.route('**/api/v1/stats/slo*', (route) =>
    route.fulfill({
      json: {
        enabled: true,
        windowDays: 30,
        objectives: [
          {
            name: 'availability', goodMeans: "answers that aren't SERVFAIL", targetPercent: 99.9, sliPercent: 99.912,
            good: 999120, total: 1000000, budgetRemainingPercent: 12, burnRates: burns([20.1, 17.5, 16.2, 3.1, 1.2]),
            alert: 'fast', summary: 'availability: …',
          },
          {
            name: 'latency', goodMeans: 'answers sent within 250 ms', targetPercent: 99, latencyMs: 250, sliPercent: 99.7,
            good: 997000, total: 1000000, budgetRemainingPercent: 70, burnRates: burns([0.2, 0.3, 0.3, 0.3, 0.3]), summary: 'latency: …',
          },
        ],
      },
    }),
  );
  await page.reload();
  const a = card.getByTestId('slo-availability');
  await expect(a).toContainText('burning fast');
  await expect(a).toContainText('99.912%');
  await expect(a).toContainText('12% of the error budget left');
  await expect(a).toContainText('1h 16×');
  await expect(card.getByTestId('slo-latency')).toContainText('on track');
  await page.unroute('**/api/v1/stats/slo*');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await expect(card).toHaveCount(0);
});

// REQ: DNS-007 (ADR-119) — the cache tile is one number for everyone (fresh, refreshed, and
// stale answers from the cache); the Advanced view splits it into fresh and refreshed.
test('dns_007 cache tile: one number, split in the Advanced view', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.route('**/api/v1/stats/summary*', (route) =>
    route.fulfill({
      json: {
        fromUnixSeconds: 0, toUnixSeconds: 1, queries: 1500, blocked: 500, blockedPercent: 33.3, cached: 600,
        refreshed: 200, cacheHitPercent: 60, forwarded: 400, nxdomain: 3, servfail: 1, activeClients: 4, latency: [],
      },
    }),
  );
  await page.goto('/#/');
  await page.reload(); // the page may already show the dashboard (a hash change doesn't reload)
  const tile = page.getByTestId('stat-cache');
  await expect(tile).toContainText('60.0%');
  await expect(tile).toContainText('600 answers');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await expect(tile).toContainText('60.0%');
  await expect(tile).toContainText(/40\.0% fresh · 20\.0% refreshed/);
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await expect(tile).toContainText('600 answers');
  await page.unroute('**/api/v1/stats/summary*');
});

// REQ: OBS-020 — Settings → System lists the listener probes: the e2e server's UDP listener
// answers its own probe (every 5 s there), and probe queries stay out of the query log.
test('obs_020 listener checks', async () => {
  await page.goto('/#/settings?tab=system');
  const card = page.getByTestId('probes');
  await expect(card).toContainText('Listener checks');
  await expect(card).toContainText('udp://127.0.0.1:15354', { timeout: 15_000 });
  await expect(card).toContainText('answers');
  const log = await page.evaluate(async () =>
    (await fetch('/api/v1/queries?name=probe.wayline.invalid&limit=5')).json(),
  );
  expect(log.items).toEqual([]);
  // REQ: API-003 (ADR-149) — the web UI's own check: a self-signed certificate says it doesn't
  // expire, and shows its names and fingerprint (stubbed: the e2e server has no [api] tls).
  const sha = Array.from({ length: 32 }, (_, i) => i.toString(16).padStart(2, '0').toUpperCase()).join(':');
  await page.route('**/api/v1/system/probes', (route) =>
    route.fulfill({
      json: {
        items: [{
          target: 'https://127.0.0.1:8053/livez', proto: 'api', listener: true, ok: true, latencyMs: 3.2,
          consecutiveFailures: 0, checkedUnixSeconds: 1, certExpiresUnixSeconds: 67_000_000_000, certDaysLeft: 770_000,
          certSha256: sha, certNames: ['localhost', '192.168.3.2'], certSelfSigned: true,
        }],
      },
    }),
  );
  await page.reload();
  await expect(card).toContainText('Web UI and API');
  await expect(card).toContainText("self-signed certificate (doesn't expire)");
  await expect(card.getByTestId('cert-names')).toContainText('localhost, 192.168.3.2');
  await expect(card.getByTestId('cert-sha256')).toContainText(sha);
  await page.unroute('**/api/v1/system/probes');
});

// REQ: OPS-010 — maintenance from the Cluster page (the e2e server runs on its own): /readyz
// turns 503 with the reason while DNS keeps answering, the banners and the health note show,
// and ending it makes the node ready again.
test('ops_010 maintenance from the Cluster page', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/cluster');
  await page.getByTestId('maintenance-open').first().click();
  const form = page.getByTestId('maintenance-form');
  await form.getByLabel('30 min').check();
  await form.getByTestId('maintenance-reason').fill('e2e SD card swap');
  await form.getByTestId('maintenance-start').click();
  const banner = page.getByTestId('maintenance-banner');
  await expect(banner).toContainText('e2e SD card swap');
  const ready = await page.request.get('/readyz');
  expect(ready.status()).toBe(503);
  expect(await ready.json()).toEqual({ ready: false, reason: 'maintenance' });
  expect((await page.request.get('/readyz?startup=1')).status()).toBe(200);
  expect(await query('nas.e2e.test')).toBe(0);
  await page.getByTestId('health-icon').click();
  await expect(page.getByTestId('health-maintenance')).toContainText('e2e SD card swap');
  await page.keyboard.press('Escape');
  await page.goto('/#/');
  await expect(page.getByTestId('maintenance-app-banner')).toContainText('e2e SD card swap');
  await page.goto('/#/cluster');
  await page.getByTestId('maintenance-end-banner').click();
  await expect(banner).toHaveCount(0);
  expect((await page.request.get('/readyz')).status()).toBe(200);
});

// REQ: API-005, OBS-011 (GitHub issue #9) — the Upstreams page says Healthy, Benched, and
// Probing, not the circuit breaker's closed, open, and half_open; the breaker's own word is the
// tooltip (and stays in the API and the metrics).
test('api_005 upstream health reads in plain words', async () => {
  const upstream = (id: number, name: string, breaker: string) => ({
    breaker,
    endpoint: `tls://192.0.2.${id}`,
    failures: 0,
    failuresByKind: {},
    groups: ['default'],
    id,
    latencyEwmaMs: 5,
    name,
    requests: 10,
  });
  const isUpstreams = (url: URL) => url.pathname === '/api/v1/upstreams';
  const stub = (route: Route) =>
    route.fulfill({
      json: {
        items: [upstream(1, 'up-ok', 'closed'), upstream(2, 'up-benched', 'open'), upstream(3, 'up-probe', 'half_open')],
      },
    });
  await page.route(isUpstreams, stub);
  try {
    await page.goto('/#/upstreams');
    const word = (name: string, text: string) => page.getByRole('row', { name: new RegExp(name) }).getByText(text, { exact: true });
    await expect(word('up-ok', 'Healthy')).toBeVisible();
    await expect(word('up-benched', 'Benched')).toBeVisible();
    await expect(word('up-probe', 'Probing')).toBeVisible();
    // The pattern's own word is one hover away, for anyone who knows it.
    await expect(word('up-benched', 'Benched')).toHaveAttribute('title', 'circuit breaker: open');
    await expect(word('up-probe', 'Probing')).toHaveAttribute('title', 'circuit breaker: half_open');
    // Nobody has to decode closed, open, or half_open.
    await expect(page.locator('main')).not.toContainText('half_open');
  } finally {
    await page.unroute(isUpstreams, stub);
  }
});

// REQ: OBS-019 — the Upstreams page's Answer quality: second opinions off on the e2e server
// (it says how to turn them on), then a stubbed filtering upstream with its EDE and a
// disagreement.
test('obs_019 upstream answer quality', async () => {
  await page.goto('/#/upstreams');
  const card = page.getByTestId('upstream-quality');
  await expect(card).toContainText('Answer quality');
  await expect(card).toContainText('Second opinions are off');
  await page.route('**/api/v1/analytics/upstream-checks', (route) =>
    route.fulfill({
      json: {
        items: [
          {
            enabled: true, sampleEvery: 1000,
            upstreams: [{
              upstream: 'family-dns', same: 40, differentAddresses: 3, differentRcode: 0, filtered: 2, unanswered: 0,
              dnssecSecure: 10, dnssecInsecure: 30, dnssecBogus: 1, dnssecIndeterminate: 0,
              ede: [{ code: 17, name: 'Filtered', count: 12 }],
            }],
            recent: [{
              at: '2026-10-09T12:00:00.000Z', name: 'casino.example.org', qtype: 'A', result: 'filtered',
              upstream: 'family-dns', answer: 'NXDOMAIN', reference: 'quad9', referenceAnswer: 'NOERROR 192.0.2.7',
            }],
          },
        ],
      },
    }),
  );
  await page.reload();
  await expect(card).toContainText('2 filtered');
  await expect(card).toContainText('1 bogus');
  await expect(card).toContainText('17 Filtered: 12');
  await expect(card).toContainText('casino.example.org');
  await expect(card).toContainText('quad9: NOERROR 192.0.2.7');
  await expect(card).not.toContainText('Second opinions are off');
  await page.unroute('**/api/v1/analytics/upstream-checks');
});

// REQ: OBS-014 — acknowledging a finding hides it (and drops it from the badge) until "Show
// acknowledged"; the acknowledge itself goes to the real server. A fresh server has no
// findings yet (devices learn for a week), so the list is stubbed.
test('obs_014 acknowledge an anomaly', async () => {
  const id = '6a2c0e00a1b2c3d4';
  const acked = new Set<string>();
  const finding = {
    id,
    kind: 'rate_spike',
    client: '192.168.1.20',
    clientName: 'tablet',
    windowStart: '2026-10-08T10:00:00.000Z',
    windowSeconds: 3600,
    observed: 4100,
    baseline: 119,
    spread: 30,
    threshold: 400,
    detail: '4100 queries in an hour; usually 119 ± 30',
    nodes: ['home-pi', 'k8s'],
  };
  await page.route('**/api/v1/analytics/anomalies?*', (route) => {
    const unackedOnly = new URL(route.request().url()).searchParams.get('acknowledged') === 'false';
    const f = acked.has(id) ? { ...finding, acknowledged: { by: 'admin', at: '2026-10-08T12:00:00.000Z' } } : finding;
    return route.fulfill({ json: { items: unackedOnly && acked.has(id) ? [] : [f] } });
  });
  await page.route('**/api/v1/analytics/anomalies/*acknowledge', async (route) => {
    const res = await route.fetch();
    const body = route.request().postDataJSON() as { ids: string[] };
    if (res.ok()) {
      for (const i of body.ids) {
        if (route.request().url().endsWith('/unacknowledge')) acked.delete(i);
        else acked.add(i);
      }
    }
    await route.fulfill({ response: res });
  });
  await page.goto('/#/anomalies');
  await page.reload(); // the sidebar badge loads at start
  const badge = page.locator('a.nav[href="#/anomalies"] .count');
  await expect(badge).toHaveText('1');
  await expect(page.getByTestId('anomaly')).toContainText('Found by home-pi, k8s');
  await page.getByTestId('ack').click();
  await expect(page.getByTestId('anomaly')).toHaveCount(0);
  await expect(page.getByText('every finding in this period is acknowledged')).toBeVisible();
  await expect(badge).toHaveCount(0);
  await page.getByTestId('show-acknowledged').check();
  await expect(page.getByTestId('acknowledged')).toContainText('by admin');
  await page.getByRole('button', { name: 'Undo acknowledge' }).click();
  await expect(page.getByTestId('ack')).toBeVisible();
  await page.unroute('**/api/v1/analytics/anomalies?*');
  await page.unroute('**/api/v1/analytics/anomalies/*acknowledge');
});

// REQ: OBS-038 (ADR-161) — "Mute for this device…" fills in the device and the kind, previews through
// a dry run, and saves to the real server; the finding then counts no more (it hides, and so does
// the badge) and shows, marked, with "Show muted"; the mute is listed and can be removed. A fresh
// server has no findings, so the list is stubbed to follow the real mute.
test('obs_038 mute a kind of finding for a device', async () => {
  const muteName = '192-168-1-30-nxdomain-storm';
  let muted = false;
  const finding = {
    id: '6a2c0e00a1b2c3d5',
    kind: 'nxdomain_storm',
    client: '192.168.1.30',
    clientName: 'lg-tv',
    windowStart: '2026-10-08T10:00:00.000Z',
    windowSeconds: 60,
    observed: 225,
    baseline: 260,
    spread: 0,
    threshold: 30,
    detail: '225 NXDOMAIN answers in a minute, 87% of its 260 queries',
    nodes: [],
  };
  await page.route('**/api/v1/analytics/anomalies?*', (route) => {
    const withMuted = new URL(route.request().url()).searchParams.get('muted') === 'true';
    const f = muted ? { ...finding, mutedBy: muteName } : finding;
    return route.fulfill({ json: { items: muted && !withMuted ? [] : [f] } });
  });
  await page.route('**/api/v1/anomaly-mutes/*', async (route) => {
    const res = await route.fetch();
    const dry = new URL(route.request().url()).searchParams.get('dryRun') === 'true';
    if (res.ok() && !dry) muted = route.request().method() === 'PUT';
    await route.fulfill({ response: res });
  });
  await page.goto('/#/anomalies');
  await page.reload(); // the sidebar badge loads at start
  const badge = page.locator('a.nav[href="#/anomalies"] .count');
  await expect(badge).toHaveText('1');
  await page.getByTestId('mute').click();
  const form = page.getByTestId('mute-form');
  await expect(form.getByLabel('Device')).toHaveValue('192.168.1.30');
  await expect(form.getByRole('checkbox', { name: 'Burst of failed lookups' })).toBeChecked();
  await expect(page.getByTestId('mute-preview')).toContainText('findings created from now on');
  await form.getByLabel('Note').fill('hourly reverse-DNS sweep');
  await page.getByTestId('mute-save').click();
  await expect(page.getByTestId('mute-saved')).toBeVisible();
  // It no longer counts: the finding and the badge are gone, and the page says so.
  await expect(page.getByText('1 muted finding is hidden')).toBeVisible();
  // The confirmation outlives the finding it was about (it sits on the page, not in the card).
  await expect(page.getByTestId('mute-saved')).toBeVisible();
  await expect(badge).toHaveCount(0);
  const row = page.getByTestId('mute-row');
  await expect(row).toContainText('192.168.1.30');
  await expect(row).toContainText('Burst of failed lookups');
  await expect(row).toContainText('hourly reverse-DNS sweep');
  await page.getByTestId('show-muted').check();
  await expect(page.getByTestId('muted')).toContainText(`by ${muteName}`);
  await expect(page.getByTestId('muted')).toContainText('hourly reverse-DNS sweep');
  // Removing it brings the finding back, counted.
  await page.getByTestId('remove-mute').click();
  await expect(page.getByTestId('mute-row')).toHaveCount(0);
  await expect(page.getByTestId('muted')).toHaveCount(0);
  await expect(page.getByTestId('mute')).toBeVisible();
  await page.unroute('**/api/v1/analytics/anomalies?*');
  await page.unroute('**/api/v1/anomaly-mutes/*');
});

// REQ: OBS-038 (ADR-186) — a sweep of local addresses is its own kind: its card says what it is; a
// mute of bursts of failed lookups made for it before 0.9 (which no longer covers it) is pointed
// out; "Mute for this device…" ticks the sweep and the real server takes the kind; and the old
// mute is removed from the card. A fresh server has no findings, so the finding is stubbed; the
// mutes are real.
test('obs_038 a sweep is muted on its own and a storm-only mute is pointed out', async () => {
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const old = 'lg-tv-ptr-sweep';
  const mine = '192-168-1-30-reverse-sweep';
  const made = await r.put(`/api/v1/anomaly-mutes/${old}`, {
    headers: h,
    data: { devices: ['192.168.1.30'], kinds: ['nxdomain_storm'], note: 'hourly reverse-DNS sweep' },
  });
  expect(made.status()).toBe(200);
  const finding = {
    id: '6a2c0e00a1b2c3d6',
    kind: 'reverse_sweep',
    client: '192.168.1.30',
    clientName: 'lg-tv',
    windowStart: '2026-11-23T10:14:00.000Z',
    windowSeconds: 60,
    observed: 247,
    baseline: 254,
    spread: 0,
    threshold: 30,
    detail: '247 NXDOMAIN answers to reverse lookups of private addresses in a minute (97% of 254; at least 160 different names), e.g. 1.20.0.10.in-addr.arpa',
    nodes: [],
    stormMute: old,
  };
  await page.route('**/api/v1/analytics/anomalies?*', (route) => route.fulfill({ json: { items: [finding] } }));
  try {
    await page.goto('/#/anomalies');
    await page.reload();
    const card = page.getByTestId('anomaly');
    await expect(card).toContainText('Sweep of local addresses');
    await expect(card.getByTestId('sweep-explained')).toContainText(
      'This device looked up the names of many addresses on your network. Network scanners do this, and so do some TVs and NAS boxes, on their own, often once an hour.',
    );
    await expect(card).toContainText('Reverse lookups');
    const hint = page.getByTestId('storm-mute-hint');
    await expect(hint).toContainText(`${old} mutes Burst of failed lookups for this device`);
    await expect(hint).toContainText(`Mute the sweep, then remove ${old}`);
    // The sweep is muted on its own: its kind is ticked, and the real server takes it.
    await page.getByTestId('mute').click();
    const form = page.getByTestId('mute-form');
    await expect(form.getByRole('checkbox', { name: 'Sweep of local addresses' })).toBeChecked();
    await expect(form.getByRole('checkbox', { name: 'Burst of failed lookups' })).not.toBeChecked();
    await expect(page.getByTestId('mute-preview')).toBeVisible();
    await page.getByTestId('mute-save').click();
    await expect(page.getByTestId('mute-saved')).toBeVisible();
    const rows = page.getByTestId('mute-row');
    await expect(rows.filter({ hasText: mine })).toContainText('Sweep of local addresses');
    await expect(rows.filter({ hasText: old })).toContainText('Burst of failed lookups');
    // The old mute, removed from the card.
    await hint.getByRole('button', { name: `Remove ${old}` }).click();
    await expect(rows.filter({ hasText: old })).toHaveCount(0);
    await expect(hint).toHaveCount(0);
    await expect(rows.filter({ hasText: mine })).toHaveCount(1);
  } finally {
    for (const name of [mine, old]) await r.delete(`/api/v1/anomaly-mutes/${name}`, { headers: h });
    await page.unroute('**/api/v1/analytics/anomalies?*');
  }
});

// REQ: OPS-011 (ADR-156) — Settings → System → Support package: a preview of what it would hold, a
// download that is a real gzip, and a pseudonym map that can be fetched once.
test('ops_011 support package', async () => {
  await page.goto('/#/settings?tab=system');
  const card = page.getByTestId('support-package');
  await expect(card).toBeVisible();
  await expect(card.getByTestId('level-strict')).toBeChecked();
  // The sample of queries is offered above strict only.
  await expect(card.getByLabel('Query sample')).toHaveCount(0);
  await card.getByTestId('level-standard').check();
  await expect(card.getByLabel('Query sample')).toBeVisible();
  await card.getByTestId('level-strict').check();
  await card.getByTestId('support-preview').click();
  const files = card.getByTestId('support-file');
  await expect(files.filter({ hasText: 'config/effective.json' })).toBeVisible();
  await expect(files.filter({ hasText: 'logs/node.log' })).toBeVisible();
  await expect(files.filter({ hasText: 'node/host.json' })).toBeVisible();
  await expect(card.getByTestId('support-manifest')).toContainText('nothing was saved');
  // Make it: a download that is a gzip, then the map once.
  await card.getByTestId('keep-map').check();
  const [pkg] = await Promise.all([page.waitForEvent('download'), card.getByTestId('support-make').click()]);
  expect(pkg.suggestedFilename()).toMatch(/^wayline-support-.+\.tar\.gz$/);
  const bytes = readFileSync(await pkg.path());
  expect([bytes[0], bytes[1]]).toEqual([0x1f, 0x8b]);
  await expect(card.getByTestId('support-made')).toContainText('wayline-support-');
  await expect(files.filter({ hasText: 'MANIFEST' })).toHaveCount(0);
  await expect(files.filter({ hasText: 'config/effective.json' })).toBeVisible();
  const [map] = await Promise.all([page.waitForEvent('download'), card.getByTestId('support-map').click()]);
  expect(map.suggestedFilename()).toBe('wayline-support-map.txt');
  await expect(card.getByTestId('support-map')).toBeDisabled();
});

// REQ: OPS-011 (ADR-172) — "Every node in the cluster": the request carries `cluster`, the pseudonym map
// is switched off with it (the names never leave their nodes), and a node that is on its own says so
// instead of making a package. (The cluster itself is `deploy/cluster/e2e.sh`.)
test('ops_011 support package for the whole cluster', async () => {
  await page.goto('/#/settings?tab=system');
  const card = page.getByTestId('support-package');
  await card.getByTestId('keep-map').check();
  await card.getByTestId('cluster').check();
  await expect(card.getByTestId('keep-map')).toBeDisabled();
  await expect(card.getByTestId('keep-map')).not.toBeChecked();
  const asked = page.waitForRequest((r) => r.url().includes('/system/support-package') && r.method() === 'POST');
  await card.getByTestId('support-preview').click();
  expect(JSON.parse((await asked).postData() ?? '{}').cluster).toBe(true);
  await expect(card.getByRole('alert')).toContainText("isn't part of a cluster");
  // The refusal is a 400, which the browser logs as a console error the suite would count: expected here.
  problems.splice(0, problems.length, ...problems.filter((m) => !/status of 400/.test(m)));
  await card.getByTestId('cluster').uncheck();
  await expect(card.getByTestId('keep-map')).toBeEnabled();
});

// The header's icon buttons match: the pause button (its own component) is the same round,
// borderless button as the theme toggle, on the same line (owner report 2026-10-06).
test('header icon buttons are the same size and aligned', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  const pause = page.getByRole('button', { name: 'Pause blocking' });
  const theme = page.getByRole('button', { name: /^Theme:/ });
  await page.getByRole('heading', { level: 1 }).first().waitFor();
  const [p, t] = [await pause.boundingBox(), await theme.boundingBox()];
  expect(p && t).toBeTruthy();
  expect(Math.round(p!.width)).toBe(Math.round(t!.width));
  expect(Math.round(p!.height)).toBe(Math.round(t!.height));
  expect(Math.abs(p!.y + p!.height / 2 - (t!.y + t!.height / 2))).toBeLessThanOrEqual(1);
  expect(await pause.evaluate((b) => getComputedStyle(b).borderTopWidth)).toBe('0px');
  await page.locator('header').first().screenshot({ path: '.shots/header-buttons.png' });
});

test('lists, groups, clients, upstreams, local DNS render', async () => {
  for (const [path, text] of [
    ['/#/lists', 'e2e-block'],
    ['/#/groups', 'default'],
    ['/#/clients', '127.0.0.1'],
    ['/#/upstreams', 'nowhere'],
    ['/#/local-dns', 'nas.e2e.test'],
    ['/#/anomalies', 'Nothing unusual'],
  ]) {
    await page.goto(path);
    await expect(page.locator('main')).toContainText(text);
  }
});

test('API tokens: created once, usable, revocable', async ({ request }) => {
  await page.goto('/#/settings?tab=tokens');
  await page.getByLabel('Token name').fill('e2e');
  await page.getByRole('button', { name: 'Create token' }).click();
  const token = (await page.locator('code.token').textContent())?.trim() ?? '';
  expect(token).toMatch(/^tt_/);
  const auth = { authorization: `Bearer ${token}` };
  expect((await request.get('/api/v1/system/info', { headers: auth })).status()).toBe(200);
  expect((await request.get('/api/v1/system/info')).status()).toBe(401);
  await page.getByRole('button', { name: 'Revoke' }).click();
  await expect(page.getByText('No tokens yet.')).toBeVisible();
  expect((await request.get('/api/v1/system/info', { headers: auth })).status()).toBe(401);
});

test('admins add users; viewers see less', async () => {
  await page.goto('/#/settings?tab=users');
  await page.getByLabel('Username', { exact: true }).fill(VIEWER.user);
  await page.getByLabel('Password', { exact: true }).fill(VIEWER.pass);
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.locator('main table')).toContainText(VIEWER.user);
  // REQ: API-006 — the change is in the audit log, and the chain verifies.
  await page.getByRole('tab', { name: 'Audit log' }).click();
  await expect(page.locator('table.audit tbody tr').first()).toContainText('user.create');
  await expect(page.locator('table.audit tbody tr').first()).toContainText(VIEWER.user);
  await page.getByRole('button', { name: 'Verify chain' }).click();
  await expect(page.locator('.verify-result')).toContainText('Chain intact');
  await page.getByRole('tab', { name: 'Users' }).click();
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
  await signIn(VIEWER.user, 'wrong password!!');
  await expect(page.getByRole('alert')).toContainText('wrong username or password');
  await signIn(VIEWER.user, VIEWER.pass);
  // Signing in keeps the page; a viewer asking for the users tab gets their account instead.
  await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible();
  await expect(page.getByRole('tab', { name: 'Account' })).toHaveAttribute('aria-selected', 'true');
  await expect(page.getByRole('tab', { name: 'API tokens' })).toBeVisible();
  await expect(page.getByRole('tab', { name: 'Users' })).toHaveCount(0);
  await expect(page.getByRole('tab', { name: 'Audit log' })).toHaveCount(0);
  expect((await page.request.get('/api/v1/users')).status()).toBe(403);
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
  await page.goto('/');
  await signIn(ADMIN.user, ADMIN.pass);
  await expect(page.getByRole('heading', { name: 'Dashboard' })).toBeVisible();
});

// REQ: API-003, API-005 — signing out from Settings -> Users while the logout request is still in
// flight: the Users heading carries a help button ("Who can sign in"), so only an exact heading
// wait keeps signIn() from typing into the "Add a user" form before the sign-in form mounts.
test('api_003 signing out from the users tab waits for the sign-in form before signing in', async () => {
  await page.goto('/#/settings?tab=users');
  await expect(page.getByRole('heading', { name: 'Add a user' })).toBeVisible();
  let releaseLogout!: () => void;
  const logoutHeld = new Promise<void>((resolve) => {
    releaseLogout = resolve;
  });
  let logoutArrived!: () => void;
  const sawLogout = new Promise<void>((resolve) => {
    logoutArrived = resolve;
  });
  await page.route('**/api/v1/auth/logout', async (route) => {
    logoutArrived();
    await logoutHeld;
    await route.continue();
  });
  try {
    await page.getByRole('button', { name: 'Sign out' }).click();
    await sawLogout;
    await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toHaveCount(0);
    const attempt = signIn(VIEWER.user, 'wrong password!!');
    await expect(page.getByRole('heading', { name: 'Add a user' })).toBeVisible();
    await expect(page.getByPlaceholder('username')).toHaveValue('');
    releaseLogout();
    await attempt;
    await expect(page.getByRole('alert')).toContainText('wrong username or password');
    await signIn(ADMIN.user, ADMIN.pass);
    await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible();
  } finally {
    releaseLogout();
    await page.unroute('**/api/v1/auth/logout');
  }
});

// REQ: API-003 (issue #64) — a real 6-digit code goes through the browser's own checks: the box on
// Settings -> Account that turns two-factor on, and the one on the sign-in form. Both carried a
// `pattern` that Svelte turned into `[0-9]6`, so no code could be entered and two-factor could not
// be used from the UI at all. The codes are made here from the secret the page shows (RFC 6238).
const BASE32 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
function totpAt(secretBase32: string, ms: number): string {
  const bits = [...secretBase32.toUpperCase()].map((c) => BASE32.indexOf(c).toString(2).padStart(5, '0')).join('');
  const key = Buffer.from((bits.match(/.{8}/g) ?? []).map((b) => parseInt(b, 2)));
  const counter = Buffer.alloc(8);
  counter.writeBigUInt64BE(BigInt(Math.floor(ms / 30_000)));
  const h = createHmac('sha1', key).update(counter).digest();
  const o = h[19] & 0x0f;
  const n = ((h[o] & 0x7f) << 24) | (h[o + 1] << 16) | (h[o + 2] << 8) | h[o + 3];
  return String(n % 1_000_000).padStart(6, '0');
}

// REQ: API-003 (issue #64) — this file is one serial group on one admin, and every test after the one
// below signs in with the password alone. If it fails while two-factor is on (and maybe signed out),
// the rest would fail in a cascade that hides the real failure. So whatever happened, this puts the
// admin back: signed in (with a recovery code, which needs no clock) and without a second factor.
// It is quiet: the error that brought us here is the one to read.
async function leaveWithoutTwoFactor(recoveryCodes: string[]) {
  try {
    const status = await (await page.request.get('/api/v1/auth/status')).json();
    let csrf: string | undefined = status.csrfToken;
    let on: boolean = status.user?.totpEnabled === true;
    if (!status.authenticated) {
      // No code was ever shown to us: two-factor never got turned on.
      if (!recoveryCodes.length) return;
      const r = await page.request.post('/api/v1/auth/login', {
        data: { username: ADMIN.user, password: ADMIN.pass, recoveryCode: recoveryCodes[0] },
      });
      if (!r.ok()) return;
      const signedIn = await r.json();
      csrf = signedIn.csrfToken;
      on = signedIn.user?.totpEnabled === true;
    }
    if (on && csrf) {
      await page.request.post('/api/v1/auth/totp/disable', { data: { password: ADMIN.pass }, headers: { 'x-csrf-token': csrf } });
    }
  } catch {
    // Nothing more can be done from here.
  }
}

test('api_003 two-factor works from the browser: turn it on, sign in with a code, turn it off', async () => {
  // The helper first: RFC 6238's own secret ("12345678901234567890") at 59 s gives 94287082.
  expect(totpAt('GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ', 59_000)).toBe('287082');
  let recoveryCodes: string[] = [];
  let turnedOff = false;
  try {
    await page.goto('/#/settings?tab=account');
    await page.getByRole('button', { name: 'Set up two-factor sign-in' }).click();
    const secret = ((await page.locator('div.mono.key').textContent()) ?? '').replace(/\s/g, '');
    expect(secret).toMatch(/^[A-Z2-7]{32}$/);
    await page.getByPlaceholder('123456').fill(totpAt(secret, Date.now()));
    await page.getByRole('button', { name: 'Turn on' }).click();
    await expect(page.getByText('Save these recovery codes now.')).toBeVisible();
    recoveryCodes = (await page.locator('ul.codes li').allTextContents()).map((c) => c.trim());
    // Sign in again: the password, then the code. The server takes each time step's code once, so
    // this one is the next step's (it accepts one step of clock skew).
    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
    await signIn(ADMIN.user, ADMIN.pass);
    await expect(page.getByText('Enter the 6-digit code from your authenticator app.')).toBeVisible();
    await page.locator('input[name="totp"]').fill(totpAt(secret, Date.now() + 30_000));
    await page.getByRole('button', { name: 'Sign in' }).click();
    await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible();
    await expect(page.getByText('recovery codes left')).toBeVisible();
    // Leave the admin as the other tests expect it: no second factor.
    await page.getByLabel('Password, to turn it off').fill(ADMIN.pass);
    await page.getByRole('button', { name: 'Turn off two-factor' }).click();
    await expect(page.getByRole('button', { name: 'Set up two-factor sign-in' })).toBeVisible();
    turnedOff = true;
  } finally {
    if (!turnedOff) await leaveWithoutTwoFactor(recoveryCodes);
  }
});

// REQ: API-004, API-005 (issue #63, ADR-175) — with `disable_local_login` on, a client in the break-glass
// networks still sees the password form, which looked the same as with the flag off. The page now says
// what the form is. The server here has no provider and the flag off, so a fresh browser context gets
// the answers of `GET /auth/status` that a server with them would give (the shared page is left alone).
test('api_004 the sign-in page says when password sign-in is restricted', async () => {
  const keycloak = [{ id: 'kc', name: 'Keycloak' }];
  const answer = (over: Record<string, unknown>) => ({ setupRequired: false, authenticated: false, localLogin: true, oidc: keycloak, ...over });
  const signInPage = async (body: Record<string, unknown>) => {
    const ctx = await page.context().browser()!.newContext({ baseURL: page.url().split('/#')[0] });
    const p = await ctx.newPage();
    await p.route('**/api/v1/auth/status', (route) => route.fulfill({ json: body }));
    await p.goto('/#/');
    await expect(p.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
    return { p, close: () => ctx.close() };
  };
  const restricted = 'or, as an admin on a trusted network, with a password';
  const plain = 'or with a password';

  // The flag on, and this client is in the list: the form is there, and says what it is for.
  let w = await signInPage(answer({ passwordLoginRestricted: true }));
  await expect(w.p.getByRole('link', { name: 'Sign in with Keycloak' })).toBeVisible();
  await expect(w.p.getByText(restricted, { exact: true })).toBeVisible();
  await expect(w.p.getByText(plain, { exact: true })).toHaveCount(0);
  await expect(w.p.getByLabel('Username', { exact: true })).toBeVisible();
  await expect(w.p.getByLabel('Password', { exact: true })).toBeVisible();
  await expect(w.p.getByTestId('password-restricted')).toHaveText(
    'Password sign-in is limited to admins on trusted networks. Use it when your sign-in provider is down.',
  );
  await w.close();

  // The flag on and no provider button (it could not be set up): the line is still there.
  w = await signInPage(answer({ passwordLoginRestricted: true, oidc: [] }));
  await expect(w.p.getByTestId('password-restricted')).toBeVisible();
  await expect(w.p.getByLabel('Username', { exact: true })).toBeVisible();
  await w.close();

  // The flag off: the page is as it was, with no note.
  w = await signInPage(answer({ passwordLoginRestricted: false }));
  await expect(w.p.getByText(plain, { exact: true })).toBeVisible();
  await expect(w.p.getByText(restricted, { exact: true })).toHaveCount(0);
  await expect(w.p.getByTestId('password-restricted')).toHaveCount(0);
  await expect(w.p.getByLabel('Username', { exact: true })).toBeVisible();
  await w.close();

  // A server that does not send the field (an older one) reads as the flag off.
  w = await signInPage(answer({}));
  await expect(w.p.getByText(plain, { exact: true })).toBeVisible();
  await expect(w.p.getByTestId('password-restricted')).toHaveCount(0);
  await w.close();

  // Restricted, and this client is not in the list: the form is not offered, and the page says what it
  // said before (no note about a form that is not there).
  w = await signInPage(answer({ passwordLoginRestricted: true, localLogin: false }));
  await expect(w.p.getByText('Password sign-in is turned off on this server.')).toBeVisible();
  await expect(w.p.getByLabel('Username', { exact: true })).toHaveCount(0);
  await expect(w.p.getByTestId('password-restricted')).toHaveCount(0);
  await w.close();
});

// REQ: API-004, API-005 (issue #63, ADR-175) — an admin sees, under Settings -> Users, where password
// sign-in is allowed, from the `passwordLogin` block of `GET /users` (admins only, so not in the public
// status). The test server runs with the flag off, so the answer is rewritten per case and the route is
// taken away at the end.
test('api_004 settings shows where password sign-in is allowed', async () => {
  let policy: Record<string, unknown> | null = null;
  await page.route('**/api/v1/users', async (route) => {
    const r = await route.fetch();
    const body = await r.json();
    if (policy) body.passwordLogin = policy;
    else delete body.passwordLogin;
    await route.fulfill({ response: r, json: body });
  });
  const show = async (p: Record<string, unknown> | null) => {
    policy = p;
    await page.goto('/#/settings?tab=users');
    await page.reload();
    await expect(page.getByRole('heading', { name: /^Users/ })).toBeVisible();
    await expect(page.locator('main table')).toContainText(ADMIN.user);
    return page.getByTestId('password-sign-in');
  };
  try {
    // The flag off (what this server really says): nothing about it.
    await expect(await show(null)).toHaveCount(0);
    const block = (over: Record<string, unknown>) => ({
      restricted: true,
      networks: [] as string[],
      coversWholeNetworks: false,
      includesLoopback: false,
      loopbackIsTrustedProxy: false,
      ...over,
    });
    await expect(await show(block({ restricted: false }))).toHaveCount(0);

    // The default-shaped list: each network, a warning that it includes whole networks, and where to change it.
    const lan = ['10.0.0.0/8', '192.168.0.0/16', '127.0.0.0/8', '::1/128'];
    let card = await show(block({ networks: lan, coversWholeNetworks: true, includesLoopback: true }));
    await expect(card).toBeVisible();
    await expect(card.getByRole('heading', { name: 'Password sign-in' })).toBeVisible();
    await expect(card).toContainText('Password sign-in is limited to admins on these networks:');
    await expect(card.getByRole('listitem')).toHaveText(lan);
    await expect(card.getByText('Includes whole networks')).toBeVisible();
    await expect(card).toContainText('not just the machines you name');
    await expect(card).toContainText('allowed_admin_networks');
    await expect(card).toContainText('[auth.oidc]');
    await expect(card.getByRole('link', { name: 'Users and sign-in' })).toHaveAttribute('href', /running\/users-and-sign-in\.md#users-and-sign-in$/);
    await expect(card.getByText('reverse proxy')).toHaveCount(0);
    await expect(card.getByText('Only the machines listed')).toHaveCount(0);

    // A list of single hosts, which is what the guide recommends: information, no warning, no proxy hint (this
    // machine is not in it).
    const hosts = ['192.168.1.10/32', 'fd00::5/128'];
    card = await show(block({ networks: hosts }));
    await expect(card.getByRole('listitem')).toHaveText(hosts);
    await expect(card.getByText('Includes whole networks')).toHaveCount(0);
    await expect(card.locator('.badge')).toHaveCount(0);
    await expect(card).toContainText('Only the machines listed are shown the sign-in form');
    await expect(card.getByText('reverse proxy')).toHaveCount(0);
    await expect(card).toContainText('allowed_admin_networks');

    // This machine only, no proxy covers it: no warning, and the hint about a proxy on this machine.
    card = await show(block({ networks: ['127.0.0.0/8', '::1/128'], includesLoopback: true }));
    await expect(card.getByRole('listitem')).toHaveText(['127.0.0.0/8', '::1/128']);
    await expect(card.getByText('Includes whole networks')).toHaveCount(0);
    await expect(card.getByText('reverse proxy')).toBeVisible();
    await expect(card).toContainText('trusted_proxies');

    // This machine and a workstation: hosts, so no warning, and the same hint while no proxy covers loopback.
    card = await show(block({ networks: ['127.0.0.1/32', '192.168.1.10/32'], includesLoopback: true }));
    await expect(card.getByText('Includes whole networks')).toHaveCount(0);
    await expect(card.getByText('reverse proxy')).toBeVisible();

    // A proxy is listed but 127.0.0.1 is not inside it (the field the page reads says so): the hint stays.
    card = await show(block({ networks: ['127.0.0.0/8', '::1/128'], includesLoopback: true, loopbackIsTrustedProxy: false }));
    await expect(card.getByText('reverse proxy')).toBeVisible();

    // This machine only, with loopback a trusted proxy: nothing to add.
    card = await show(block({ networks: ['127.0.0.0/8', '::1/128'], includesLoopback: true, loopbackIsTrustedProxy: true }));
    await expect(card.getByRole('listitem')).toHaveCount(2);
    await expect(card.getByText('Includes whole networks')).toHaveCount(0);
    await expect(card.getByText('reverse proxy')).toHaveCount(0);

    // Whole networks and loopback: the warning, and no hint (the list is open to more than this machine anyway).
    card = await show(block({ networks: lan, coversWholeNetworks: true, includesLoopback: true }));
    await expect(card.getByText('reverse proxy')).toHaveCount(0);

    // No network at all: said plainly, with no empty list.
    card = await show(block({ networks: [] }));
    await expect(card).toContainText('nobody can sign in with a password');
    await expect(card.getByRole('listitem')).toHaveCount(0);
    await expect(card.getByText('Includes whole networks')).toHaveCount(0);
  } finally {
    await page.unroute('**/api/v1/users');
  }
  // The route is gone: the real answer again, and no card.
  await page.reload();
  await expect(page.locator('main table')).toContainText(ADMIN.user);
  await expect(page.getByTestId('password-sign-in')).toHaveCount(0);
});

// REQ: API-004 (ADR-175) — `allowed_admin_networks` may repeat an entry (the configuration check does not
// refuse it), and the card lists what the server sends: both rows, and no error. The list used to be keyed on
// the network's text, which Svelte refuses when two keys are equal (an error in a development build, a row
// lost or misplaced in a production one). Read through `GET /users` rewritten as in the test above.
test('api_004 settings shows a repeated network on both of its rows', async () => {
  const errors: string[] = [];
  const onConsole = (m: { type(): string; text(): string }) => {
    if (m.type() === 'error') errors.push(m.text());
  };
  const onPageError = (e: Error) => errors.push(String(e));
  page.on('console', onConsole);
  page.on('pageerror', onPageError);
  const rows = ['192.168.1.10/32', '10.0.0.7/32', '192.168.1.10/32'];
  await page.route('**/api/v1/users', async (route) => {
    const r = await route.fetch();
    const body = await r.json();
    body.passwordLogin = {
      restricted: true,
      networks: rows,
      coversWholeNetworks: false,
      includesLoopback: false,
      loopbackIsTrustedProxy: false,
    };
    await route.fulfill({ response: r, json: body });
  });
  try {
    await page.goto('/#/settings?tab=users');
    await page.reload();
    await expect(page.locator('main table')).toContainText(ADMIN.user);
    const card = page.getByTestId('password-sign-in');
    await expect(card.getByRole('listitem')).toHaveText(rows);
    // Away and back: the card is drawn from what the page already holds, and the page then loads the list
    // again, which redraws the rows from the same text.
    await page.goto('/#/settings?tab=account');
    await expect(page.getByTestId('password-sign-in')).toHaveCount(0);
    await page.goto('/#/settings?tab=users');
    await expect(card.getByRole('listitem')).toHaveText(rows);
    await expect(page.locator('main table')).toContainText(ADMIN.user);
    await expect(card.getByRole('listitem')).toHaveText(rows);
    expect(errors, 'no error in the console').toEqual([]);
  } finally {
    page.off('console', onConsole);
    page.off('pageerror', onPageError);
    await page.unroute('**/api/v1/users');
  }
  await page.reload();
  await expect(page.locator('main table')).toContainText(ADMIN.user);
  await expect(page.getByTestId('password-sign-in')).toHaveCount(0);
});

// REQ: OBS-003 (ADR-171) — "everything except": each negated filter keeps exactly the rows its filter
// leaves out (the two add up to the whole window), a flag without its filter is refused, and the
// Queries page writes and reads the flags: the Match menu's "is not", and the "not" chip for statuses.
test('obs_003 the query log can keep what a filter does not match', async () => {
  // One query each: a name asked again would climb the cache page's top list (by hits), which a
  // later test reads.
  expect(await query('neg-a.cache.e2e.test')).toBe(0);
  expect(await query('neg-b.cache.e2e.test')).toBe(0);
  type Row = { name: string; status: string; qtype: string; client: string; rcode?: string | null };
  const rows = async (q: string, to?: string) => {
    const r = await page.request.get(`/api/v1/queries?${q}&from=-1h${to ? `&to=${encodeURIComponent(to)}` : ''}&limit=1000`);
    expect(r.status(), q).toBe(200);
    return (await r.json()) as { items: Row[]; nextCursor?: string | null };
  };
  await expect.poll(async () => (await rows('name=neg-')).items.length, { timeout: 20_000 }).toBe(2);
  // One window for every count below, so a probe query logged meanwhile can't move them. It ends
  // in the past, where the log is whole (it is flushed about once a second), and more than a second
  // after our rows: the API reads `to` in whole seconds, so a row less than a second before it can
  // fall outside.
  await page.waitForTimeout(3000);
  const to = new Date(Date.now() - 1500).toISOString();
  const all = await rows('', to);
  expect(all.nextCursor ?? null, 'the whole window fits in one page').toBeNull();
  const cases: [string, (r: Row) => boolean][] = [
    ['name=neg-a', (r) => r.name.includes('neg-a')],
    ['name=neg-a.cache.e2e.test&match=exact', (r) => r.name === 'neg-a.cache.e2e.test'],
    ['name=cache.e2e.test&match=suffix', (r) => r.name.endsWith('cache.e2e.test')],
    ['name=neg-*.cache.e2e.test&match=glob', (r) => /^neg-.\.cache\.e2e\.test$/.test(r.name)],
    ['name=^neg-[ab][.]cache&match=regex', (r) => /^neg-[ab][.]cache/.test(r.name)],
    ['status=forwarded', (r) => r.status === 'forwarded'],
    ['qtype=A', (r) => r.qtype === 'A'],
    ['client=127.0.0.1', (r) => r.client === '127.0.0.1'],
    ['rcode=NOERROR', (r) => r.rcode === 'NOERROR'],
  ];
  for (const [q, keeps] of cases) {
    const flag = `${q.split('=')[0]}Not`;
    const positive = await rows(q, to);
    const negated = await rows(`${q}&${flag}=true`, to);
    expect(positive.items.every(keeps), q).toBe(true);
    expect(negated.items.some(keeps), `${q} negated`).toBe(false);
    expect(positive.items.length + negated.items.length, `${q}: the match and its negation make the window`).toBe(all.items.length);
  }
  expect((await rows('name=neg-a', to)).items).toHaveLength(1);
  expect((await rows('name=neg-a&nameNot=true', to)).items.filter((r) => r.name.startsWith('neg-'))).toHaveLength(1);
  // A flag without its filter is refused, naming it.
  for (const flag of ['nameNot', 'clientNot', 'statusNot', 'qtypeNot', 'rcodeNot']) {
    const r = await page.request.get(`/api/v1/queries?${flag}=true&from=-1h`);
    expect(r.status(), flag).toBe(400);
    expect(await r.text()).toContain(flag);
  }
  // The page reads the flag from the address and writes it back.
  await page.goto('/#/queries?name=neg-a.cache.e2e.test&match=exact&nameNot=true&from=-1h');
  await expect(page.locator('select[name="match"]')).toHaveValue('!exact');
  await expect(page.locator('table.log tbody tr').first()).toBeVisible();
  await expect(page.locator('table.log tbody')).not.toContainText('neg-a.cache.e2e.test');
  await page.locator('select[name="match"]').selectOption('substring');
  await page.getByRole('button', { name: 'Search', exact: true }).click();
  await expect(page).not.toHaveURL(/nameNot/);
  await expect(page.locator('table.log tbody')).toContainText('neg-a.cache.e2e.test');
  // The "not" chip turns the chosen statuses around.
  await page.goto('/#/queries?status=blocked&from=-1h');
  await expect(page.locator('table.log tbody tr').first()).toBeVisible();
  await page.getByTestId('status-not').click();
  await expect(page).toHaveURL(/statusNot=true/);
  await expect(page.locator('table.log tbody')).not.toContainText('blocked');
  await expect(page.locator('table.log tbody tr').first()).toBeVisible();
});

test('works at phone width (360 px)', async () => {
  await page.setViewportSize({ width: 360, height: 740 });
  await page.goto('/#/queries');
  await expect(page.getByRole('heading', { name: 'Query log' })).toBeVisible();
  const menu = page.getByRole('navigation', { name: 'Main' });
  await page.getByRole('button', { name: 'Menu' }).click();
  await page.getByRole('link', { name: 'Dashboard' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' })).toBeVisible();
  await expect(menu).toBeHidden();
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
  expect(overflow).toBeLessThanOrEqual(0);
  // The menu closes on the page you're already on (no route change), on a tap beside it,
  // and on Esc: it covers its own button, so it must never stay stuck open.
  await page.getByRole('button', { name: 'Menu' }).click();
  await expect(menu).toBeVisible();
  await menu.getByRole('link', { name: 'Dashboard' }).click();
  await expect(menu).toBeHidden();
  await page.getByRole('button', { name: 'Menu' }).click();
  await page.getByTestId('menu-scrim').click({ position: { x: 350, y: 400 } });
  await expect(menu).toBeHidden();
  await page.getByRole('button', { name: 'Menu' }).click();
  await page.keyboard.press('Escape');
  await expect(menu).toBeHidden();
});

// REQ: OPS-003 — every e2e query comes from 127.0.0.1 (infrastructure), so 100+ of them
// make client IPs look masked: the banner says so and links to the fix.
test('ops_003 masked client IPs raise a banner', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await Promise.all(Array.from({ length: 120 }, (_, i) => query(`m${i}.nas.e2e.test`).catch(() => -1)));
  // A slow runner can drop some of those UDP queries (CI flake 2026-10-04): keep sending small
  // batches until the detector has seen its 100.
  let batch = 0;
  await expect
    .poll(
      async () => {
        const masked = (await (await page.request.get('/api/v1/system/info')).json()).clientIpsMasked;
        if (!masked) {
          batch += 1;
          await Promise.all(
            Array.from({ length: 20 }, (_, i) => query(`m${batch}-${i}.nas.e2e.test`).catch(() => -1)),
          );
        }
        return masked?.sources ?? [];
      },
      { timeout: 30_000 },
    )
    .toContain('127.0.0.1');
  await expect(async () => {
    await page.reload();
    await expect(page.getByTestId('masked-banner')).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(page.getByTestId('masked-banner')).toContainText('127.0.0.1');
  await expect(page.getByRole('link', { name: 'How to fix it' })).toHaveAttribute('href', /seeing-real-client-ips/);
});

// REQ: FLT-005 (ADR-050, T3.14 AC) — devices on a group's network are in that group: the
// Groups card shows the network and traffic, the dashboard charts traffic by group, and the
// query log filters by group.
test('flt_005 network groups: cards, chart, and query-log filter', async () => {
  for (let i = 0; i < 5; i++) await query(`g${i}.nas.e2e.test`).catch(() => -1);
  await page.goto('/#/groups');
  const card = page.getByTestId('group-card').filter({ hasText: 'lab' });
  await expect(card).toContainText('127.0.0.0/8');
  await expect(async () => {
    await page.reload();
    await expect(card.locator('dd').first()).not.toHaveText('0', { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await page.goto('/#/');
  // Traffic by group is a view of the chart in the Advanced view.
  const groupsView = page.getByTestId('dashboard-chart').getByRole('button', { name: 'Groups', exact: true });
  await expect(groupsView).toHaveCount(0);
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await groupsView.click();
  await expect(page.getByRole('figure', { name: 'Traffic by group' })).toBeVisible();
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await page.getByLabel('Group').selectOption('lab');
  await expect(listOf('Top domains')).toContainText('nas.e2e.test');
  await page.goto('/#/queries?group=lab');
  await expect(page.locator('table.log tbody tr').first().locator('.group-chip')).toHaveText('lab');
  const r = await page.request.get('/api/v1/queries?group=lab&limit=5');
  expect(r.status()).toBe(200);
  expect((await r.json()).items.every((x: { group: string }) => x.group === 'lab')).toBe(true);
  expect((await page.request.get('/api/v1/queries?group=nope')).status()).toBe(400);
  // The clients list shows the group each client gets from its network.
  await page.goto('/#/clients');
  const seen = page.locator('section.card', { hasText: 'Seen in the last hour' });
  await expect(seen.locator('tbody tr', { hasText: '127.0.0.1' }).locator('.group-chip')).toHaveText('lab');
});

// REQ: CLU-008 — the Cluster page on a standalone node says so and how to start a cluster.
test('clu_008 cluster page on a standalone node', async () => {
  await page.goto('/#/cluster');
  await expect(page.getByRole('heading', { name: 'Cluster' })).toBeVisible();
  await expect(page.getByTestId('cluster-standalone')).toContainText('wayline cluster init');
  expect((await (await page.request.get('/api/v1/cluster')).json()).enabled).toBe(false);
});

// REQ: API-010 (T3.10 AC) — name a device from the top-clients widget; the name shows at once in
// the widget, the query log (past rows included), and the live tail.
test('api_010 name a device from the dashboard', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  const widget = listOf('Top clients');
  // A slow form load must not wipe what was typed (CI flake on 2026-10-04): delay it.
  const slow = '**/api/v1/clients';
  await page.route(slow, async (r) => {
    await new Promise((done) => setTimeout(done, 800));
    await r.continue();
  });
  await widget.getByRole('button', { name: '127.0.0.1', exact: true }).click();
  await page.getByRole('menuitem', { name: 'Name this device…' }).click();
  await page.getByLabel('Name', { exact: true }).fill('Test laptop');
  await page.unroute(slow);
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByRole('status')).toContainText('Saved');
  await page.keyboard.press('Escape');
  await expect(widget).toContainText('Test laptop');
  // History is relabelled (names are resolved when read).
  await page.goto('/#/queries');
  await expect(page.locator('table.log tbody tr').first()).toContainText('Test laptop');
  // New queries in the live tail carry the name too.
  await page.getByLabel('Live').check();
  await expect(page.locator('.live-toggle .badge')).toContainText('streaming');
  await query('api010.nas.e2e.test').catch(() => -1); // no upstream: logged as servfail
  const liveRow = page.locator('table.log tbody tr', { hasText: 'api010.nas.e2e.test' });
  await expect(liveRow).toContainText('Test laptop');
  await page.getByLabel('Live').uncheck();
});

// REQ: API-002, AGT-002, AGT-003 — the same change through the API: dry run, If-Match,
// Idempotency-Key, validation, delete, audit.
test('api_010 device API: dry run, versions, idempotency', async () => {
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = (extra: Record<string, string> = {}) => ({ 'x-csrf-token': csrf, ...extra });
  const list = await r.get('/api/v1/clients');
  const version = Number((list.headers()['etag'] ?? '"0"').replaceAll('"', ''));
  const laptop = (await list.json()).items.find((c: { name: string }) => c.name === 'Test laptop');
  expect(laptop).toMatchObject({ source: 'api', match: ['127.0.0.1'] });

  const rename = { name: 'Renamed laptop', match: ['127.0.0.1'], groups: ['default'] };
  const url = '/api/v1/clients/Test%20laptop';
  // Dry run: reported, not applied.
  const dry = await r.put(`${url}?dryRun=true`, { headers: h(), data: rename });
  expect(dry.status()).toBe(200);
  expect(await dry.json()).toMatchObject({ applied: false, configVersion: version, after: { name: 'Renamed laptop' } });
  // A stale version is refused.
  const stale = await r.put(url, { headers: h({ 'if-match': `"${version + 99}"` }), data: rename });
  expect(stale.status()).toBe(412);
  expect((await stale.json()).code).toBe('version_conflict');
  // An unknown group is refused with the reason.
  const bad = await r.put(url, { headers: h(), data: { ...rename, groups: ['nope'] } });
  expect(bad.status()).toBe(422);
  expect((await bad.json()).detail).toContain('nope');
  // Applied once; the retry replays the first answer; the key can't be reused for another change.
  const key = `e2e-${Date.now()}`;
  const first = await r.put(url, { headers: h({ 'if-match': `"${version}"`, 'idempotency-key': key }), data: rename });
  expect(first.status()).toBe(200);
  const applied = await first.json();
  expect(applied).toMatchObject({ applied: true, configVersion: version + 1 });
  const again = await r.put(url, { headers: h({ 'if-match': `"${version}"`, 'idempotency-key': key }), data: rename });
  expect(again.headers()['idempotency-replayed']).toBe('true');
  expect(await again.json()).toEqual(applied);
  const reused = await r.put(url, { headers: h({ 'idempotency-key': key }), data: { ...rename, name: 'Other' } });
  expect(reused.status()).toBe(409);
  // Past query-log rows now show the new name.
  const rows = (await (await r.get('/api/v1/queries?client=127.0.0.1&limit=5')).json()).items;
  expect(rows.length).toBeGreaterThan(0);
  for (const row of rows) expect(row.clientName).toBe('Renamed laptop');
  // Audited with the author.
  const audit = (await (await r.get('/api/v1/audit?action=client.put')).json()).items;
  expect(audit[0]).toMatchObject({ action: 'client.put', target: 'Test laptop', actor: 'admin' });
  // Forget it: the address comes back.
  expect((await r.delete('/api/v1/clients/Renamed%20laptop', { headers: h() })).status()).toBe(200);
  const after = (await (await r.get('/api/v1/queries?client=127.0.0.1&limit=1')).json()).items[0];
  expect(after.clientName).toBeUndefined();
});

// REQ: API-011 (T3.11 AC) — a novice opens a "?" panel and sees its diagram; Explain draws the
// decision; Simple hides detail that Advanced shows.
test('api_011 help panels, diagrams, and simple/advanced', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/lists');
  await page.getByRole('button', { name: 'Help: Block or allow whole categories of sites' }).click();
  const panel = page.getByTestId('help-panel');
  await expect(panel).toBeVisible();
  await expect(panel).toContainText('When you');
  await expect(panel.getByRole('img')).toHaveAttribute('aria-label', /blocks it/);
  await page.keyboard.press('Escape');
  await expect(panel).toHaveCount(0);

  await page.goto('/#/explain?name=ads.e2e.test&client=127.0.0.1');
  await expect(page.getByTestId('explain-flow').getByRole('img')).toHaveAttribute('aria-label', /blocks it.*\(list e2e-block\)/);

  // Simple (the default) hides each list's source; Advanced shows it, and is remembered.
  await page.goto('/#/lists');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await expect(page.locator('main')).not.toContainText('Lines');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await expect(page.locator('main')).toContainText('Lines');
  await page.reload();
  await expect(page.getByRole('button', { name: 'Advanced', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
});

// REQ: DOC-006 (ADR-226) — a topic's "Full documentation" link names the page that holds the
// section: the start page for an anchor (`filter-lists`), a topic page for `page#anchor`
// (`monitoring#query-log`), so the "?" lands on the text and not on a stub.
test('doc_006 help links name the page that holds the section', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const docs = 'https://github.com/miguellzzz72-source/wayline/blob/main/docs/';
  await page.goto('/#/lists');
  await page.getByRole('button', { name: 'Help: Block or allow whole categories of sites' }).click();
  await expect(page.getByRole('link', { name: 'Full documentation' })).toHaveAttribute('href', docs + 'running.md#filter-lists');
  await page.keyboard.press('Escape');
  await page.goto('/#/queries');
  await page.getByRole('button', { name: 'Help: See every question your devices ask' }).click();
  await expect(page.getByRole('link', { name: 'Full documentation' })).toHaveAttribute('href', docs + 'running/monitoring.md#query-log');
  await page.keyboard.press('Escape');
});

// REQ: API-011 (T3.12 AC) — a novice creates nas.home.arpa and sends corp.example elsewhere through
// the wizards, without docs; DNS answers at once; the API does the same with dry-run.
test('api_011 names on my network: wizards, DNS, and the API', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/local-dns');
  await expect(page.getByRole('heading', { name: 'Names on my network' })).toBeVisible();

  await page.getByRole('button', { name: 'Set up my home domain', exact: true }).click();
  await expect(page.getByRole('textbox', { name: 'Home domain', exact: true })).toHaveValue('home.arpa');
  await page.getByRole('button', { name: 'Next' }).click();
  await page.getByRole('textbox', { name: 'Device name', exact: true }).fill('nas');
  await page.getByRole('textbox', { name: 'Address', exact: true }).fill('192.168.1.10');
  await expect(page.getByTestId('change-preview')).toContainText('nas.home.arpa gets the address 192.168.1.10');
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByRole('status')).toContainText('nas.home.arpa now answers');
  await page.keyboard.press('Escape');
  await expect(page.locator('main')).toContainText('nas.home.arpa');
  expect(await query('nas.home.arpa')).toBe(0); // NOERROR, answered locally

  await page.getByRole('button', { name: 'Send a domain to another server', exact: true }).click();
  await page.getByRole('textbox', { name: 'Domain', exact: true }).fill('corp.example');
  await page.getByRole('textbox', { name: 'Server address', exact: true }).fill('10.0.0.53');
  await expect(page.getByTestId('change-preview')).toContainText('asked of 10.0.0.53');
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByRole('status')).toContainText('corp.example');
  await page.keyboard.press('Escape');
  await expect(page.locator('main')).toContainText('udp://10.0.0.53');

  // Explain confirms both paths.
  await page.goto('/#/explain?name=nas.home.arpa&client=127.0.0.1');
  await expect(page.getByTestId('explain-flow').getByRole('img')).toHaveAttribute('aria-label', /your own names/);
  await page.goto('/#/explain?name=intranet.corp.example&client=127.0.0.1');
  await expect(page.getByTestId('explain-flow').getByRole('img')).toHaveAttribute('aria-label', /server you chose/);

  // The API: dry run, validation, and the same change.
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const dry = await r.put('/api/v1/records/printer.home.arpa?dryRun=true', { headers: h, data: { records: [{ type: 'A', value: '192.168.1.20' }] } });
  expect(await dry.json()).toMatchObject({ applied: false, after: { name: 'printer.home.arpa' } });
  expect((await (await r.get('/api/v1/records')).json()).items.map((n: { name: string }) => n.name)).not.toContain('printer.home.arpa');
  const bad = await r.put('/api/v1/records/printer.home.arpa', { headers: h, data: { records: [{ type: 'A', value: 'printer' }] } });
  expect(bad.status()).toBe(422);
  const file = await r.put('/api/v1/records/nas.e2e.test', { headers: h, data: { records: [{ type: 'A', value: '10.1.1.1' }] } });
  expect(file.status()).toBe(409);
  const fwDry = await r.put('/api/v1/forwards/lab.example?dryRun=true', { headers: h, data: { servers: ['tls://10.0.0.9'] } });
  expect(await fwDry.json()).toMatchObject({ applied: false, after: { domain: 'lab.example', servers: ['tls://10.0.0.9'] } });
  expect((await r.delete('/api/v1/forwards/corp.example', { headers: h })).status()).toBe(200);
  expect((await r.delete('/api/v1/records/nas.home.arpa', { headers: h })).status()).toBe(200);
  expect(await query('nas.home.arpa').catch(() => -1)).not.toBe(0);
});

// REQ: API-011, FLT-013 (ADR-199, GitHub issue #114) — when a client group's own upstream servers chose the upstream group, the
// Explain flow's sentence and the Route card both say so, and the flow doesn't say "the server you chose for that domain". This
// one-node test server has no such group, so the explanation is the real one with its route stubbed. Without `source` (an older
// server), a route is shown as a route, as before.
test('api_011 explain says when a group sends its questions to its own upstream servers', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  let source: string | undefined = 'group_upstreams';
  await page.route('**/api/v1/explain?**', async (route) => {
    const body = await (await route.fetch()).json();
    body.outcome = 'resolved';
    delete body.block;
    body.route = source ? { group: 'family', routed: true, source } : { group: 'family', routed: true };
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  try {
    await page.goto('/#/explain?name=www.example.org&client=127.0.0.1');
    const flow = page.getByTestId('explain-flow').getByRole('img');
    await expect(flow).toHaveAttribute('aria-label', /asks the group's own upstream servers.*\(upstream group family\)/);
    await expect(page.getByTestId('explain-route')).toContainText("Upstream group family (the group's own upstream servers)");
    await expect(flow).not.toHaveAttribute('aria-label', /server you chose/);
    source = undefined;
    await page.reload();
    await expect(flow).toHaveAttribute('aria-label', /server you chose for that domain/);
    await expect(page.getByTestId('explain-route')).toContainText('Upstream group family (matched a route)');
  } finally {
    await page.unroute('**/api/v1/explain?**');
  }
});

// REQ: FLT-005 (T6.12, ADR-067) — a quick rule from "Why?": allow a blocked name for this
// device for an hour; DNS stops blocking it at once, the Rules page shows it with its
// countdown, and removing it blocks the name again. No list is recompiled.
test('flt_005 quick rule: allow for 1 hour from the query log', async () => {
  expect(await query('ads.e2e.test')).toBe(0); // blocked: 0.0.0.0
  await page.goto('/#/queries?status=blocked&name=ads.e2e.test&match=exact');
  await page.getByRole('button', { name: 'Explain & rule' }).first().click();
  const form = page.getByTestId('quick-rule-form');
  await expect(form.getByRole('textbox', { name: 'Domain' })).toHaveValue('ads.e2e.test');
  await expect(form.getByRole('combobox', { name: 'Duration' })).toHaveValue('60');
  await form.getByRole('textbox', { name: 'Note' }).fill('e2e game');
  await form.getByRole('button', { name: 'Save rule' }).click();
  await expect(page.getByTestId('quick-rule-saved')).toContainText('allowed for');
  await page.keyboard.press('Escape');

  // Not blocked any more: it goes upstream (unreachable in this test, so not a 0.0.0.0 answer).
  expect(await query('ads.e2e.test').catch(() => -1)).not.toBe(0);

  await page.goto('/#/rules');
  const table = page.getByTestId('rules-table');
  await expect(table).toContainText('ads.e2e.test');
  await expect(table).toContainText('e2e game');
  await expect(table).toContainText(/in (59m|1h)/);

  // The query log attributes the decision to the rule.
  // (The allowed query is logged once its upstream attempt ends, a few seconds later here, and
  // longer on a starved runner: 20 s wasn't enough with every core busy.)
  await page.goto('/#/queries?name=ads.e2e.test&match=exact');
  await expect
    .poll(
      async () => {
        await page.reload();
        return page.locator('table.log tbody').innerText();
      },
      { timeout: 60_000, intervals: [1000] },
    )
    .toContain('quick allow');

  // Removing it: the lists decide again.
  await page.goto('/#/rules');
  await page.getByTestId('rules-table').getByRole('button', { name: 'Remove' }).click();
  await expect(page.locator('main')).toContainText('No quick rules');
  expect(await query('ads.e2e.test')).toBe(0);
});

// REQ: FLT-005 (T20.1, ADR-162, GitHub issue #57) — Edit a quick rule in place: the form starts
// from the rule, the end time stays unless a new duration is picked, the rule keeps its ID and
// its start, DNS follows at once (the old domain is no longer allowed, and there is no second
// rule), and the confirmation stays on the page after the row is redrawn.
test('flt_005 edit a quick rule in place', async () => {
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const put = await r.put('/api/v1/rules/e2e-edit', {
    headers: h,
    data: { action: 'allow', domain: 'ads.e2e.test', forMinutes: 120, note: 'first' },
  });
  expect(put.status()).toBe(200);
  expect(await query('ads.e2e.test').catch(() => -1)).not.toBe(0); // allowed by the rule
  const before = (await (await r.get('/api/v1/rules')).json()).items[0];
  expect(before.id).toBe('e2e-edit');
  await page.waitForTimeout(1100); // a refreshed start would differ by a second

  await page.goto('/#/rules');
  await page.getByTestId('rules-table').getByRole('button', { name: 'Edit' }).click();
  const form = page.getByTestId('quick-rule-edit-form');
  await expect(form.getByRole('textbox', { name: 'Domain' })).toHaveValue('ads.e2e.test');
  await expect(form.getByRole('textbox', { name: 'Note' })).toHaveValue('first');
  await expect(form.getByRole('combobox', { name: 'Duration' })).toHaveValue('keep');
  await form.getByRole('textbox', { name: 'Domain' }).fill('other.e2e.test');
  await form.getByRole('textbox', { name: 'Note' }).fill('second');
  await form.getByRole('button', { name: 'Save changes' }).click();
  await expect(page.getByTestId('rule-edited')).toContainText('Rule updated.');
  await expect(page.getByTestId('rule-edited')).toContainText('other.e2e.test'); // the new domain, not the old
  await expect(page.getByTestId('rule-edit-row')).toHaveCount(0);

  const after = (await (await r.get('/api/v1/rules')).json()).items;
  expect(after).toHaveLength(1);
  expect(after[0]).toMatchObject({ id: 'e2e-edit', domain: 'other.e2e.test', note: 'second' });
  expect(after[0].created).toBe(before.created);
  expect(after[0].createdBy).toBe(before.createdBy);
  expect(after[0].expires).toBe(before.expires);
  expect(await query('ads.e2e.test')).toBe(0); // the list blocks it again: the old rule is gone

  // Cancel leaves the rule alone.
  await page.getByTestId('rules-table').getByRole('button', { name: 'Edit' }).click();
  await page.getByTestId('quick-rule-edit-form').getByRole('button', { name: 'Cancel' }).click();
  await expect(page.getByTestId('rule-edit-row')).toHaveCount(0);
  await page.getByTestId('rules-table').getByRole('button', { name: 'Remove' }).click();
  await expect(page.locator('main')).toContainText('No quick rules');
});

// REQ: FLT-005 (ADR-067) — an expiring rule stops applying at its expiry without a restart,
// the sweep removes it within seconds, and the audit log records `rule.expire`.
test('flt_005 quick rules expire on their own and are audited', async () => {
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const expires = new Date(Date.now() + 4000).toISOString().replace(/\.\d+Z$/, 'Z');
  const put = await r.put('/api/v1/rules/e2e-expiring', {
    headers: h,
    data: { action: 'allow', domain: 'ads.e2e.test', devices: ['127.0.0.1'], expires },
  });
  expect(put.status()).toBe(200);
  expect(await query('ads.e2e.test').catch(() => -1)).not.toBe(0); // allowed while it lasts
  await expect
    .poll(async () => (await (await r.get('/api/v1/rules')).json()).items.length, { timeout: 20_000, intervals: [1000] })
    .toBe(0);
  expect(await query('ads.e2e.test')).toBe(0); // the list blocks it again
  const audit = await (await r.get('/api/v1/audit?limit=20')).json();
  expect(JSON.stringify(audit)).toContain('rule.expire');
  // Mistakes are refused with a reason.
  const past = await r.put('/api/v1/rules/e2e-past', {
    headers: h,
    data: { action: 'block', domain: 'x.e2e.test', expires: '2020-01-01T00:00:00Z' },
  });
  expect(past.status()).toBe(422);
  const unknownGroup = await r.put('/api/v1/rules/e2e-bad', {
    headers: h,
    data: { action: 'block', domain: 'x.e2e.test', groups: ['nope'] },
  });
  expect(unknownGroup.status()).toBe(422);
});

// REQ: CLU-008, CLU-009 (T6.14) — the topology matches GET /cluster: a controller with 3 pods on
// two Kubernetes nodes and a Pi; 8 pods on one node fold into "+3"; a pod down is red; selecting
// a pod opens its site and highlights its row (pod name, Kubernetes node, share, cache).
test('clu_008 cluster topology', async () => {
  const node = (o: Record<string, unknown>) => ({
    ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.1.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, restarts: 0, cacheEntries: 500,
    cacheHitPercent: 80, querySharePercent: 10, ...o,
  });
  const pod = (name: string, kube: string, o: Record<string, unknown> = {}) =>
    node({ nodeId: `id-${name}`, site: 'k8s', ephemeral: true, pod: `wayline-resolver-${name}`, kubeNode: kube, ...o });
  const view = (pods: ReturnType<typeof node>[]) => ({
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-ctl', newestConfigSeq: 9, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'primary',
    nodes: [
      node({ nodeId: 'id-ctl', site: 'k8s', role: 'primary', thisNode: true, link: 'self', rttMs: null, pod: 'wayline-756965cdc7-8j9h9', kubeNode: 'k3s-node-with-a-long-name-1', qps: 40, querySharePercent: 40 }),
      node({ nodeId: 'id-pi', site: 'home-raspberry-pi-in-the-hall-closet', rttMs: 4, qps: 30, querySharePercent: 30, restarts: 2 }),
      ...pods,
    ],
  });
  let current = view([
    pod('aaaaa', 'k3s-1', { qps: 20, querySharePercent: 20 }),
    pod('bbbbb', 'k3s-2', { qps: 10, querySharePercent: 10, cacheHitPercent: 55 }),
    pod('ccccc', 'k3s-2', { up: false, qps: 0, querySharePercent: null }),
  ]);
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: current }));
  // REQ: CLU-013 — this server runs alone: the rollout reads are part of the example too.
  await page.route('**/api/v1/cluster/rollout', (route) => route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '1.9', stage: 'none', nodes: [] } }));
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  await page.goto('/#/cluster');
  const topo = page.getByTestId('cluster-topology');
  await expect(topo.getByTestId('topology-site')).toHaveCount(2);
  await expect(topo.getByTestId('topology-node')).toHaveCount(2); // controller and Pi
  await expect(topo.getByTestId('topology-pod')).toHaveCount(3);
  await expect(topo).toContainText('node k3s-1 · 1 replica pod');
  await expect(topo).toContainText('node k3s-2 · 2 replica pods');
  await expect(topo).toContainText('4 ms'); // the Pi's round trip, measured by this node
  // Long pod and site names are shortened in the middle to fit (the full name is in the tooltip).
  await expect(topo.getByTestId('topology-node').first()).toContainText(/tellta.*….*-8j9h9/);
  // The primary is marked as such; the Pi is a replica.
  await expect(topo.getByTestId('topology-node').first().getByTestId('topology-role')).toHaveText('PRIMARY');
  await expect(topo.getByTestId('topology-node').nth(1).getByTestId('topology-role')).toHaveText('replica');
  await expect(topo.getByTestId('topology-site').nth(1).locator('text').first()).toHaveText(/^home-.*….*closet$/);
  await expect(topo.locator('.pod.bad')).toHaveCount(1);
  await expect(topo.locator('path.link.bad')).toHaveCount(1); // the k3s-2 group has a pod down

  // Selecting a pod opens its site in the table and highlights its row.
  await topo.getByRole('button', { name: /wayline-resolver-bbbbb/ }).click();
  const row = page.locator('#node-id-bbbbb');
  await expect(row).toHaveClass(/selected/);
  await expect(row).toContainText('wayline-resolver-bbbbb on k3s-2');
  await expect(row).toContainText('10.0% of queries');
  await expect(row).toContainText('cache: 55.0% hits');
  await expect(page.locator('#node-id-pi')).toContainText('2 restarts');

  // Updates with the page (every 5 s): 8 pods on one node fold into 5 + "+3".
  current = view(Array.from({ length: 8 }, (_, i) => pod(`p${i}xxx`, 'k3s-1')));
  await expect(topo.getByTestId('topology-pod')).toHaveCount(6, { timeout: 10_000 });
  await expect(topo).toContainText('+3');
  await expect(topo).toContainText('node k3s-1 · 8 replica pods');
  await page.unroute('**/api/v1/cluster');
  await page.unroute('**/api/v1/cluster/rollout');
  await page.unroute('**/api/v1/cluster/versions');
});

// REQ: CLU-008 (ADR-056) — a witness only votes: up, it isn't drawn as not ready or
// behind, and its row says so; a replica in the same state, or a witness that's down, still is.
test('clu_008 a healthy witness is not shown as a fault', async () => {
  const node = (o: Record<string, unknown>) => ({
    ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.1.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 12, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, restarts: 0, cacheEntries: null,
    cacheHitPercent: null, querySharePercent: 50, ...o,
  });
  // What a healthy witness reports: version 0, never ready, no uptime.
  const votes = { eligible: false, configSeq: 0, configLag: 12, behindSeconds: 86400, ready: false, qps: 0, uptimeSeconds: 0, querySharePercent: 0 };
  const view = (o: Record<string, unknown>) => ({
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-pi', newestConfigSeq: 12, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'primary',
    nodes: [
      node({ nodeId: 'id-pi', site: 'home', role: 'primary', thisNode: true, link: 'self', rttMs: null }),
      node({ nodeId: 'id-attic', site: 'attic', ...votes, ...o }),
    ],
  });
  let current = view({ witness: true });
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: current }));
  await page.route('**/api/v1/cluster/rollout', (route) => route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '1.12', stage: 'none', nodes: [] } }));
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  // The test before ends on the Cluster page, and a hash change to the page already shown doesn't
  // open it again (its next read is up to 5 s away): open another page first, so it reads at once.
  await page.goto('/#/');
  await page.goto('/#/cluster');
  const topo = page.getByTestId('cluster-topology');
  const chip = topo.getByRole('button', { name: /id-attic/ });
  const row = page.locator('#node-id-attic');
  await expect(chip).toHaveAttribute('aria-label', /up, votes only/);
  await expect(chip).not.toHaveAttribute('aria-label', /behind|not ready/);
  await expect(topo.locator('.chip.warn, path.link.warn')).toHaveCount(0);
  await expect(row).toContainText('votes only');
  await expect(row).not.toContainText(/behind|not ready/);
  // Its second line says so in place of queries it doesn't answer, and the legend says what
  // green means for a witness.
  await expect(chip.locator('text.sub')).toHaveText('votes only · 3 ms');
  await expect(topo.locator('.legend')).toContainText('it only votes');
  // A replica in the same state is behind and not ready.
  current = view({ witness: false });
  await expect(row).toContainText('not ready', { timeout: 10_000 });
  await expect(row).toContainText('12 behind');
  await expect(topo.locator('.chip.warn')).toHaveCount(1);
  await expect(chip.locator('text.sub')).toHaveText('0 q/s · 0% · 3 ms');
  await expect(topo.locator('.legend')).not.toContainText('only votes');
  // A witness that's down is red.
  current = view({ witness: true, up: false, connected: false });
  await expect(topo.locator('path.link.bad')).toHaveCount(1, { timeout: 10_000 });
  await expect(row).toContainText('down');
  await page.unroute('**/api/v1/cluster');
  await page.unroute('**/api/v1/cluster/rollout');
  await page.unroute('**/api/v1/cluster/versions');
});

// REQ: DNS-006, API-005 (T6.13) — the cache: a cached answer shows up in a lookup (the UI
// card and the API), a flush removes it and says how many, and viewers can look but not flush.
test('dns_006 cache lookup and flush', async () => {
  await query('www.cache.e2e.test'); // routed to the stub upstream (server.mjs)
  const r = page.request;
  await expect
    .poll(async () => (await (await r.get('/api/v1/cache/lookup?name=www.cache.e2e.test')).json()).entries.length, {
      timeout: 10_000,
    })
    .toBeGreaterThan(0);
  await page.goto('/#/cache'); // T6.15: its own page (Settings links to it)
  const card = page.getByTestId('cache-card');
  await card.getByRole('textbox', { name: 'Name to look up' }).fill('www.cache.e2e.test');
  await card.getByRole('button', { name: 'Look up' }).click();
  await expect(card.getByTestId('cache-entries')).toContainText('NOERROR');
  await card.getByRole('button', { name: 'Flush this name' }).click();
  await expect(card.getByTestId('cache-flushed')).toContainText(/Removed [1-9]/);
  await expect(card).toContainText('Nothing cached for');
  const stats = await (await r.get('/api/v1/cache/stats')).json();
  expect(stats.items.length).toBe(1);
  // A viewer may look but not flush.
  const viewer = await page.context().browser()!.newContext({ baseURL: page.url().split('/#')[0] });
  const vr = viewer.request;
  const st = await (await vr.get('/api/v1/auth/status')).json();
  const login = await vr.post('/api/v1/auth/login', {
    headers: { 'x-csrf-token': st.csrfToken ?? '' },
    data: { username: VIEWER.user, password: VIEWER.pass },
  });
  expect(login.ok()).toBeTruthy();
  const csrf = (await (await vr.get('/api/v1/auth/status')).json()).csrfToken as string;
  expect((await vr.get('/api/v1/cache/stats')).status()).toBe(200);
  expect((await vr.post('/api/v1/cache/flush', { headers: { 'x-csrf-token': csrf }, data: {} })).status()).toBe(403);
  await viewer.close();
});

// REQ: DNS-006, OBS-003 (T6.15) — the Cache page: this node's hit rate, how full it is, its
// settings and start; what it holds by kind and its top entries (sortable); Settings links here.
test('dns_006 cache page', async () => {
  await query('top.cache.e2e.test'); // the stub upstream: one cacheable answer
  await query('top.cache.e2e.test'); // and a hit
  await page.goto('/#/cache');
  const node = page.getByTestId('cache-node');
  await expect(node).toHaveCount(1);
  // DNS-007 (ADR-119): fresh answers and those refreshed in the background, as one number.
  await expect(node.getByTestId('cache-answered')).toContainText('last hour');
  await expect(node).toContainText('Answered from the cache');
  await expect(node.getByTestId('cache-warm')).toContainText('cold (keeping the cache across restarts is off)');
  // REQ: OBS-021 — a fresh server has too few lookups to judge the size.
  await expect(node.getByTestId('cache-sizing')).toContainText('learning');
  await expect(node.getByTestId('cache-sizing')).toContainText('Not enough lookups yet');
  await node.getByText('Settings', { exact: true }).click();
  await expect(node.getByTestId('cache-settings')).toContainText('Serve stale');
  const top = page.getByTestId('cache-top');
  // `exact`: a timeline marker's label ("2 lists refreshed: ...") matches "Refresh" as a substring.
  await page.getByRole('button', { name: 'Refresh', exact: true }).click();
  await expect(top).toContainText('top.cache.e2e.test');
  await expect(page.getByTestId('cache-makeup')).toContainText(/[1-9]\d* answers?/);
  // The most-hit entry first; sorting by size and expiry also lists it.
  const firstName = top.locator('tbody tr').first().locator('td').first();
  await expect(firstName).toHaveText('top.cache.e2e.test');
  await page.getByLabel('Sort by').selectOption('expiring');
  await expect(top).toContainText('top.cache.e2e.test');
  // Clicking a name fills in the lookup below.
  await top.getByRole('button', { name: 'top.cache.e2e.test' }).first().click();
  const card = page.getByTestId('cache-card');
  await expect(card.getByRole('textbox', { name: 'Name to look up' })).toHaveValue('top.cache.e2e.test');
  await expect(card.getByTestId('cache-entries')).toContainText('NOERROR');
  // The API: top entries need a known sort.
  expect((await page.request.get('/api/v1/cache/entries?sort=nope')).status()).toBe(400);
  // ADR-121 — the Cache link is under Settings → Query handling, updates under System.
  await page.goto('/#/settings?tab=queries');
  await expect(page.getByRole('link', { name: 'Cache page' })).toHaveAttribute('href', '#/cache');
  await page.goto('/#/settings?tab=system');
  // REQ: OPS-004 — "Check now" (admins): a local build isn't compared with releases, so the
  // status stays "newer" and nothing is fetched.
  const check = page.waitForResponse('**/api/v1/system/update-check');
  await page.getByTestId('check-updates').click();
  expect((await check).status()).toBe(200);
  await expect(page.getByTestId('updates')).toContainText('Newer than the published');
});

// REQ: DNS-006, CLU-008 (T6.15) — the Cache page scales with the cluster: with 8 nodes, each
// name is listed once (hits summed, "N of 8" nodes, per-node detail on demand), and the makeup
// is one row per node, the first 6 shown.
test('dns_006 cache page with many nodes', async () => {
  const pods = Array.from({ length: 8 }, (_, i) => `wayline-resolver-${i}`);
  const entry = (name: string, hits: number, ttl: number) => ({
    name, qtype: 'A', rcode: 'NOERROR', answers: 1, authentic: false, dnssecOk: false,
    ttlLeftSeconds: ttl, ageSeconds: 10, bytes: 180, hits,
  });
  const makeup = { positive: 90, nxdomain: 6, nodata: 3, servfail: 1, stale: 2, validated: 40 };
  await page.route('**/api/v1/cache/entries**', (route) =>
    route.fulfill({
      json: {
        missingNodes: [],
        items: pods.map((node, i) => ({
          node,
          makeup,
          // Every node holds popular.example; the first three also hold three.example.
          entries: [entry('popular.example', 10, 100 + i), ...(i < 3 ? [entry('three.example', 5, 50)] : [])],
        })),
      },
    }),
  );
  await page.goto('/#/cache');
  const top = page.getByTestId('cache-top');
  await expect(top.locator('tbody tr')).toHaveCount(2); // two names, not 11 rows
  const first = top.locator('tbody tr').first();
  await expect(first).toContainText('popular.example');
  await expect(first).toContainText('8 of 8');
  await expect(first).toContainText('80'); // 8 × 10 hits
  await expect(top.locator('tbody tr').nth(1)).toContainText('3 of 8');
  await first.getByRole('button', { name: '8 of 8' }).click();
  await expect(top.locator('tr.detail')).toContainText('wayline-resolver-7');
  const makeupRows = page.getByTestId('cache-makeup').locator('tbody tr');
  await expect(makeupRows).toHaveCount(6);
  await page.getByRole('button', { name: 'Show all 8 nodes' }).click();
  await expect(makeupRows).toHaveCount(8);
  await page.unroute('**/api/v1/cache/entries**');
});

// REQ: FLT-009 (T7.1) — pause blocking from the header and resume it; the API refuses bad
// input (no minutes, too many, an unknown group).
test('flt_009 pause and resume blocking', async () => {
  await page.goto('/#/');
  await page.getByRole('button', { name: 'Pause blocking' }).click();
  await page.getByRole('menuitem', { name: '5 minutes', exact: true }).click();
  const pill = page.getByTestId('blocking-paused');
  await expect(pill).toContainText(/Blocking paused · [45] min left/);
  const st = await (await page.request.get('/api/v1/blocking')).json();
  expect(st.items[0].pauses[0].group ?? null).toBeNull();
  await pill.getByRole('button', { name: 'Resume' }).click();
  await expect(pill).toHaveCount(0);
  const csrf = (await (await page.request.get('/api/v1/auth/status')).json()).csrfToken as string;
  const post = (data: object) =>
    page.request.post('/api/v1/blocking/pause', { headers: { 'x-csrf-token': csrf }, data });
  expect((await post({})).status()).toBe(400);
  expect((await post({ minutes: 5000 })).status()).toBe(400);
  expect((await post({ minutes: 5, group: 'nope' })).status()).toBe(400);
  // A group pause shows as a count, not as everyone paused.
  expect((await post({ minutes: 5, group: 'lab' })).status()).toBe(200);
  await page.reload();
  await expect(page.getByTestId('groups-paused')).toContainText('1 group paused');
  await page.request.post('/api/v1/blocking/resume', { headers: { 'x-csrf-token': csrf }, data: {} });
});

// The help drawer reads the same wherever its "?" sits (owner report: from the Quick rules
// page title it took the heading's size).
test('api_011 help drawer text is body-sized everywhere', async () => {
  const size = async () => {
    const p = page.getByRole('dialog').locator('p').first();
    await expect(p).toBeVisible();
    const px = await p.evaluate((el) => getComputedStyle(el).fontSize);
    await page.keyboard.press('Escape');
    return px;
  };
  // The header's "?" (the reference), then the one in the Quick rules title.
  await page.goto('/#/rules');
  await page.locator('header.top').getByRole('button', { name: /help/i }).first().click();
  const reference = await size();
  await page.getByRole('heading', { name: 'Quick rules' }).getByRole('button').click();
  expect(await size()).toBe(reference);
});

// REQ: API-002 (T7.5, ADR-069) — upstreams and lists through the API: add, override the
// files' entry, refuse a change that breaks the configuration, and revert.
// REQ: AGT-007 (T7.1) — an agent's plan waits for an operator: the header says so, the
// Agent changes page shows what it does and why, and approving it lets the agent apply it.
test('agt_007 approve an agent plan in the UI', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const token = (
    await (
      await r.post('/api/v1/tokens', {
        headers: { 'x-csrf-token': csrf },
        data: { name: 'ui-agent', kind: 'agent', scopes: ['analytics:read', 'config:write:rules'] },
      })
    ).json()
  ).token as string;
  const mcp = async (name: string, args: Record<string, unknown>) => {
    const res = await r.post('/mcp', {
      headers: { authorization: `Bearer ${token}`, accept: 'application/json, text/event-stream' },
      data: { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } },
    });
    return (await res.json()).result as { isError: boolean; structuredContent?: Record<string, unknown> };
  };
  const planned = await mcp('plan_block_domain', { domain: 'plan.e2e.test', groups: ['default'], reason: 'the e2e asked' });
  expect(planned.isError).toBe(false);
  const id = planned.structuredContent!.planId as string;
  expect((await mcp('apply_plan', { planId: id })).isError).toBe(true);

  await page.goto('/#/');
  await expect(page.getByTestId('agent-inbox')).toHaveText('1 agent change to review', { timeout: 20000 });
  await page.getByTestId('agent-inbox').click();
  await expect(page.getByRole('heading', { name: 'Agent changes' })).toBeVisible();
  const card = page.getByTestId('plan').filter({ hasText: 'Block plan.e2e.test' });
  await expect(card).toContainText('waiting for approval');
  await expect(card).toContainText('the e2e asked');
  await expect(card).toContainText('agent:ui-agent (owner: admin)');
  await card.getByRole('button', { name: 'Approve' }).click();
  await expect(card).toContainText('approved');
  await expect(card).toContainText('Decided by');

  const applied = await mcp('apply_plan', { planId: id });
  expect(applied.isError).toBe(false);
  await expect(card).toContainText('applied', { timeout: 10000 });
  expect((await (await r.get('/api/v1/rules')).json()).items.map((x: { id: string }) => x.id)).toContain('agent-block-plan-e2e-test');
  expect((await r.delete('/api/v1/rules/agent-block-plan-e2e-test', { headers: { 'x-csrf-token': csrf } })).status()).toBe(200);
});

// REQ: API-002 (T7.5, ADR-069) — the Lists and Upstreams pages add, change, and revert entries
// with a preview first; the config files are never rewritten.
test('api_002 lists and upstreams are edited from the UI', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/lists');
  const lists = page.getByTestId('editor-list');
  await lists.getByRole('button', { name: 'Add list' }).click();
  await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ui-extra');
  await page.getByRole('textbox', { name: 'Rules', exact: true }).fill('||ui-extra.e2e.test^');
  // REQ: API-002 (T9.12) — try the draft before saving it.
  await page.getByRole('button', { name: 'Test it' }).click();
  await expect(page.getByTestId('form-action-result')).toContainText('Works: 1 rules from 1 lines');
  // Exact: each list's row has a "Check now" button too (ADR-206).
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).toBeVisible();
  await page.getByRole('button', { name: 'Apply' }).click();
  const row = lists.getByTestId('entry-row').filter({ hasText: 'ui-extra' });
  await expect(row).toContainText('added here');
  await expect(row).toContainText('1 rules');
  await row.getByRole('button', { name: 'Remove' }).click();
  await expect(row).toHaveCount(0);

  // An upstream from the files: overridden, then back to the files' version.
  await page.goto('/#/upstreams');
  const ups = page.getByTestId('editor-upstream');
  const router = ups.getByTestId('entry-row').filter({ hasText: 'router' });
  await expect(router).toContainText('config file');
  await router.getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByRole('textbox', { name: 'Name', exact: true })).toHaveValue('router');
  await page.getByRole('textbox', { name: 'Address', exact: true }).fill('udp://127.0.0.1:15399');
  // The e2e fake upstream answers there (T9.12).
  await page.getByRole('button', { name: 'Test it' }).click();
  await expect(page.getByTestId('form-action-result')).toContainText('Works: answered NOERROR');
  await page.getByRole('button', { name: 'Check' }).click();
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(router).toContainText('overrides the file');
  await router.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(router).toContainText('config file');
});

test('api_002 upstreams and lists can be added, overridden, and reverted', async () => {
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const overrides = async () =>
    ((await (await r.get('/api/v1/config/entries')).json()).items as { kind: string; name: string; source: string }[])
      .filter((o) => o.source !== 'file')
      .map((o) => `${o.kind}:${o.name}:${o.source}`)
      .sort();
  // A dry run changes nothing.
  let res = await r.put('/api/v1/upstreams/extra?dryRun=true', { headers: h, data: { url: 'udp://127.0.0.1:9' } });
  expect(res.status()).toBe(200);
  expect((await res.json()).applied).toBe(false);
  expect(await overrides()).toEqual([]);
  // Added, and an override of the files' "router".
  expect((await r.put('/api/v1/upstreams/extra', { headers: h, data: { url: 'udp://127.0.0.1:9' } })).status()).toBe(200);
  res = await r.put('/api/v1/upstreams/router', { headers: h, data: { url: 'udp://127.0.0.1:15399', timeout_ms: 900 } });
  expect(res.status()).toBe(200);
  expect(await overrides()).toEqual(['upstream:extra:added', 'upstream:router:override']);
  // Hiding the only upstream of the default group is refused, and says what to do.
  res = await r.delete('/api/v1/upstreams/nowhere', { headers: h });
  expect(res.status()).toBe(422);
  expect(JSON.stringify(await res.json())).toContain('only upstream in upstream group');
  // REQ: API-002 (T9.22) — removing an upstream a group shares takes it out of the group too.
  expect((await r.put('/api/v1/upstream-groups/router', { headers: h, data: { members: ['router', 'extra'] } })).status()).toBe(200);
  res = await r.delete('/api/v1/upstreams/extra?dryRun=true', { headers: h });
  expect(res.status()).toBe(200);
  expect((await res.json()).impact).toContain('upstream group `router`');
  expect((await r.delete('/api/v1/upstreams/extra', { headers: h })).status()).toBe(200);
  const groups = (await (await r.get('/api/v1/config/entries')).json()).items as { kind: string; name: string; definition: { members?: string[] } }[];
  expect(groups.find((g) => g.kind === 'upstream_group' && g.name === 'router')?.definition.members).toEqual(['router']);
  // Revert the overrides.
  expect((await r.delete('/api/v1/upstream-groups/router', { headers: h })).status()).toBe(200);
  expect((await r.delete('/api/v1/upstreams/router', { headers: h })).status()).toBe(200);
  expect(await overrides()).toEqual([]);
  // A list: added, then removed.
  res = await r.put('/api/v1/lists/e2e-extra', { headers: h, data: { rules: ['||extra.e2e.test^'] } });
  expect(res.status()).toBe(200);
  expect(await overrides()).toEqual(['list:e2e-extra:added']);
  expect((await r.delete('/api/v1/lists/e2e-extra', { headers: h })).status()).toBe(200);
  expect(await overrides()).toEqual([]);
});

// REQ: AGT-012 (T8.6) — the Analyze page runs vqlog: a top list linked to the query log, a cost
// estimate without scanning, and a mistake shown with its hint.
test('agt_012 analyze page', async () => {
  for (let i = 0; i < 3; i++) await query('ads.e2e.test').catch(() => -1);
  await page.goto('/#/analyze?q=' + encodeURIComponent('from -1h | where status = blocked | top 5 name'));
  const result = page.getByTestId('vqlog-result');
  await expect(async () => {
    await page.getByRole('button', { name: 'Run' }).click();
    await expect(result.getByRole('link', { name: 'ads.e2e.test', exact: true })).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(result).toContainText('As understood: from -1h | where status = blocked | by name | stats count');
  await expect(page.getByTestId('vqlog-cost')).toContainText('Matched');
  await page.getByRole('button', { name: 'Estimate cost' }).click();
  await expect(page.getByTestId('vqlog-cost')).toContainText('Estimate: up to');
  await page.getByLabel('vqlog query').fill('top 5 colour');
  await page.getByLabel('vqlog query').press('Control+Enter');
  await expect(page.getByRole('alert')).toContainText('unknown key');
  await expect(page.getByRole('alert')).toContainText('Keys: name, domain');
  // The browser logs that 400; it's the expected answer to the typo, not a page problem.
  for (let i = problems.length - 1; i >= 0; i--) if (problems[i].includes('status of 400')) problems.splice(i, 1);
  // An example chip fills the box and runs it.
  await page.getByRole('button', { name: 'Queries per hour, with latency' }).click();
  // The query reads the log and groups it: seconds on a busy machine.
  await expect(result.locator('thead')).toContainText('p95(latency)', { timeout: 30_000 });
});

// REQ: T8.3, API-010 (T8.6) — a device found over mDNS shows under Discovered and its name is
// suggested when naming it; groups show answer settings; zones are listed.
test('t8_6 discovered devices, group settings, and zones', async () => {
  const { createSocket } = await import('node:dgram');
  const label = (s: string) => [Buffer.from([s.length]), Buffer.from(s)];
  const msg = Buffer.concat([
    Buffer.from([0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
    ...label('printer-e2e'),
    ...label('local'),
    Buffer.from([0, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 127, 0, 0, 9]),
  ]);
  const sock = createSocket('udp4');
  await new Promise<void>((done) => sock.send(msg, 15353, '127.0.0.1', () => done()));
  sock.close();
  await page.goto('/#/clients?tab=discovered');
  const found = page.getByTestId('discovered');
  await expect(async () => {
    await page.reload();
    await expect(found.locator('tbody tr', { hasText: 'printer-e2e' })).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  const row = found.locator('tbody tr', { hasText: 'printer-e2e' });
  await expect(row).toContainText('mDNS');
  await expect(row).toContainText('not named yet');
  await row.getByRole('button', { name: '127.0.0.9' }).click();
  await row.getByRole('menuitem', { name: 'Name this device…' }).click();
  await expect(page.getByLabel('Name', { exact: true })).toHaveValue('printer-e2e');
  await page.keyboard.press('Escape');

  await page.goto('/#/groups');
  const card = page.getByTestId('group-card').filter({ hasText: 'ipv6only' });
  await expect(card.getByTestId('group-dns64')).toContainText('DNS64 on (64:ff9b::/96)');
  await expect(card.getByTestId('group-rewrites')).toContainText('tv.e2e.test → 192.168.1.30');
  await expect(card.getByTestId('group-answers')).toContainText('Rebinding protection on; blocks answers in 203.0.113.0/24');

  await page.goto('/#/local-dns');
  const zones = page.getByTestId('zones');
  await expect(zones.locator('tbody tr', { hasText: 'zone.e2e.test' })).toContainText('ipv6only');
});

// REQ: API-002, T8.2 (ADR-181) — a UniFi router added under Discovered: its key is pasted once
// (no key-file field), saved by the server, never shown back, and the row says it is saved; a new
// address needs it again, and a pasted key needs an https:// address (both refused by the server
// and shown); then it's removed. Every address is loopback or a reserved name in a dry run.
// Each request is awaited by its response before what it shows is checked, so no check passes on
// what was there before (the field's help text also says "sent only over https"). The two expected
// 422s are let through as their console messages arrive (`expectedRefusal`) until later requests
// have been answered and shown: a refusal's console message can come after the page shows it.
test('api_002 routers are added and changed in the UI', async () => {
  // Several 30 s waits below: more than the default 30 s for the whole test (review round 2, R5).
  test.setTimeout(90_000);
  // A request to this router (PUT as a dry run or not, or DELETE), awaited by its response. An
  // apply is answered once the change is stored and the configuration reloaded on the node's main
  // loop; the build VM has been seen to stall for seconds right after the server starts, so each
  // wait is 30 s, and what the page shows after a response is given CI's 15 s.
  const routerCall = (method: string, dry: boolean) =>
    page.waitForResponse(
      (r) => r.request().method() === method && r.url().includes('/api/v1/routers/udm-e2e') && r.url().includes('dryRun=true') === dry,
      { timeout: 30_000 },
    );
  const answered = async (p: ReturnType<typeof routerCall>, status: number) => expect((await p).status()).toBe(status);
  const settle = { timeout: 15_000 };
  const refusal = (text: RegExp) => page.getByRole('alert').filter({ hasText: text });
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/clients?tab=discovered');
  const editor = page.getByTestId('editor-router');
  await editor.getByRole('button', { name: 'Add router' }).click();
  await page.getByLabel('Name', { exact: true }).fill('udm-e2e');
  // This page is on 127.0.0.1: no plain-HTTP warning.
  await expect(page.getByTestId('editor-notice')).toHaveCount(0);
  await page.getByLabel('Address', { exact: true }).fill('https://127.0.0.1:1');
  await expect(page.getByLabel('API key file', { exact: true })).toHaveCount(0);
  await page.getByLabel('API key', { exact: true }).fill('e2e-secret-key');
  await page.getByLabel("Don't check the certificate", { exact: true }).check();
  let call = routerCall('PUT', true);
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await answered(call, 200);
  const preview = page.getByTestId('entry-preview');
  await expect(preview).toBeVisible(settle);
  await expect(preview).not.toContainText('e2e-secret-key');
  call = routerCall('PUT', false);
  await page.getByRole('button', { name: 'Apply' }).click();
  await answered(call, 200);
  const row = editor.getByTestId('entry-row').filter({ hasText: 'udm-e2e' });
  await expect(row).toContainText('added here', settle);
  await expect(row).toContainText('unifi · https://127.0.0.1:1');
  await expect(row.getByTestId('entry-status')).toHaveText('key saved');

  await row.getByRole('button', { name: 'Edit' }).click();
  const key = page.getByLabel('API key', { exact: true });
  await expect(key).toHaveValue('');
  await expect(key).toHaveAttribute('placeholder', 'Saved. Type a new API key to replace it.');
  expectedRefusal = /status of 422/;
  try {
    // A new address needs the key again (it isn't sent to an endpoint it wasn't entered for).
    await page.getByLabel('Address', { exact: true }).fill('https://127.0.0.2:1');
    call = routerCall('PUT', true);
    await page.getByRole('button', { name: 'Check', exact: true }).click();
    await answered(call, 422);
    await expect(refusal(/enter it again/)).toBeVisible(settle);
    // A pasted key isn't sent over http:// (a dry run: nothing is contacted).
    await page.getByLabel('Address', { exact: true }).fill('http://router.example.test');
    await key.fill('e2e-secret-key-2');
    call = routerCall('PUT', true);
    await page.getByRole('button', { name: 'Check', exact: true }).click();
    await answered(call, 422);
    await expect(refusal(/sent only over https/)).toBeVisible(settle);
    await page.getByLabel('Address', { exact: true }).fill('https://127.0.0.2:1');
    call = routerCall('PUT', true);
    await page.getByRole('button', { name: 'Check', exact: true }).click();
    await answered(call, 200);
    // The editor sends the pasted key, never the key file the entry names (the server keeps it).
    const sent = (await call).request().postDataJSON() as Record<string, unknown>;
    expect(sent.api_key).toBe('e2e-secret-key-2');
    expect(Object.keys(sent).filter((k) => k.endsWith('_file'))).toEqual([]);
    call = routerCall('PUT', false);
    await page.getByRole('button', { name: 'Apply' }).click();
    await answered(call, 200);
    await expect(row).toContainText('unifi · https://127.0.0.2:1', settle);
    await expect(row.getByTestId('entry-status')).toHaveText('key saved');
  } finally {
    // Requests made after both refusals have been answered and shown, and a page's events come in
    // order: the refusals' console messages are in.
    expectedRefusal = null;
  }

  call = routerCall('DELETE', false);
  await row.getByRole('button', { name: 'Remove' }).click();
  await answered(call, 200);
  await expect(row).toHaveCount(0, settle);
});

// REQ: API-002, T8.2 (ADR-181) — the Routers editor warns on a plain-HTTP page opened from another
// machine (a pasted key then crosses the network unencrypted), not over https or on this machine.
test('api_002 the plain-HTTP notice is for a page reached over the network', () => {
  const cases: [string, string, boolean][] = [
    ['http:', '192.168.1.5', true],
    ['http:', 'wayline.lan', true],
    ['http:', '127.0.0.1', false],
    ['http:', '127.1.2.3', false],
    ['http:', 'localhost', false],
    ['http:', '[::1]', false],
    ['http:', '127.0.0.1.example.test', true],
    ['https:', '192.168.1.5', false],
  ];
  for (const [protocol, hostname, shown] of cases) {
    expect(plainHttpPage({ protocol, hostname }), `${protocol}//${hostname}`).toBe(shown);
  }
});

// REQ: T8.2 (ADR-224) — a MikroTik router: a RouterOS user and its password, typed once and saved
// to a file like a key.
test('t8_2 a MikroTik router is added in the UI', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/clients?tab=discovered');
  const editor = page.getByTestId('editor-router');
  await editor.getByRole('button', { name: 'Add router' }).click();
  await page.getByLabel('Name', { exact: true }).fill('mt-e2e');
  await page.getByLabel('Type', { exact: true }).selectOption('mikrotik');
  await page.getByLabel('Address', { exact: true }).fill('https://127.0.0.1:1');
  await page.getByLabel('Username (MikroTik, FRITZ!Box; UniFi instead of an API key)', { exact: true }).fill('wayline');
  await page.getByLabel('Password (UniFi, MikroTik, FRITZ!Box)', { exact: true }).fill('e2e-routeros-pass');
  await page.getByLabel("Don't check the certificate", { exact: true }).check();
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).not.toContainText('e2e-routeros-pass');
  await page.getByRole('button', { name: 'Apply' }).click();
  const row = editor.getByTestId('entry-row').filter({ hasText: 'mt-e2e' });
  await expect(row).toContainText('mikrotik · https://127.0.0.1:1');
  await row.getByRole('button', { name: 'Remove' }).click();
  await expect(row).toHaveCount(0);
});

// REQ: OBS-010 (T9.6) — the Alerts page: add a destination, send it a test, add a rule that
// fires, see it under "Now" with the delivery, then remove both.
test('obs_010 alerts page: destinations, test, rules', async () => {
  test.setTimeout(120_000); // the rule fires on the next 5 s check
  const { createServer } = await import('node:http');
  const got: string[] = [];
  const hook = createServer((req, res) => {
    let b = '';
    req.on('data', (c) => (b += c));
    req.on('end', () => {
      got.push(b);
      res.end('ok');
    });
  });
  await new Promise<void>((r) => hook.listen(18998, '127.0.0.1', () => r()));
  try {
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.goto('/#/alerts');
    await expect(page.locator('h1', { hasText: 'Alerts' })).toBeVisible();
    // Advanced: the rule's threshold.
    await page.getByRole('button', { name: 'Advanced', exact: true }).click();
    const dests = page.getByTestId('editor-alert_destination');
    await dests.getByRole('button', { name: 'Add destination' }).click();
    await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ui-hook');
    await page.getByLabel('Type', { exact: true }).selectOption('webhook');
    await page.getByRole('textbox', { name: 'Address', exact: true }).fill('http://127.0.0.1:18998/alert');
    await page.getByRole('button', { name: 'Check' }).click();
    await expect(page.getByTestId('entry-preview')).toBeVisible();
    await page.getByRole('button', { name: 'Apply' }).click();
    const row = dests.getByTestId('entry-row').filter({ hasText: 'ui-hook' });
    await expect(row).toContainText('webhook: http://127.0.0.1:18998/alert');
    await row.getByRole('button', { name: 'Send test' }).click();
    await expect(dests.getByTestId('row-action-result')).toContainText('sent');
    expect(got.some((b) => b.includes('This is a test alert'))).toBe(true);

    // ADR-209: a Telegram destination has no address; its row names the chat. Nothing is sent.
    await dests.getByRole('button', { name: 'Add destination' }).click();
    await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ui-telegram');
    await page.getByLabel('Type', { exact: true }).selectOption('telegram');
    await page.getByRole('textbox', { name: 'Chat ID (Telegram)', exact: true }).fill('-1001234567890');
    await page.getByRole('textbox', { name: 'Bot token file (Telegram)', exact: true }).fill('/run/secrets/telegram-bot-token');
    await page.getByRole('button', { name: 'Check' }).click();
    await expect(page.getByTestId('entry-preview')).toBeVisible();
    await page.getByRole('button', { name: 'Apply' }).click();
    const bot = dests.getByTestId('entry-row').filter({ hasText: 'ui-telegram' });
    await expect(bot).toContainText('telegram: -1001234567890');
    await bot.getByRole('button', { name: 'Remove' }).click();
    await expect(bot).toHaveCount(0);

    const rules = page.getByTestId('editor-alert_rule');
    await rules.getByRole('button', { name: 'Add rule' }).click();
    await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ui-disk');
    await page.getByLabel('When', { exact: true }).selectOption('disk_full');
    await page.getByRole('group', { name: 'Send to' }).getByLabel('ui-hook').check();
    await page.getByRole('spinbutton', { name: 'For at least (seconds)' }).fill('0');
    await page.getByRole('spinbutton', { name: 'Threshold (%)' }).fill('0.1');
    await page.getByRole('button', { name: 'Check' }).click();
    await page.getByRole('button', { name: 'Apply' }).click();
    await expect(rules.getByTestId('entry-row').filter({ hasText: 'ui-disk' })).toContainText('disk_full → ui-hook');
    const now = page.getByTestId('alerts-now');
    await expect(async () => {
      await page.reload();
      await expect(now).toContainText('ui-disk', { timeout: 2000 });
      await expect(now).toContainText('delivered', { timeout: 2000 });
    }).toPass({ timeout: 45_000 });
    expect(got.some((b) => b.includes('"rule":"ui-disk"'))).toBe(true);

    await rules.getByTestId('entry-row').filter({ hasText: 'ui-disk' }).getByRole('button', { name: 'Remove' }).click();
    await expect(rules.getByTestId('entry-row').filter({ hasText: 'ui-disk' })).toHaveCount(0);
    await row.getByRole('button', { name: 'Remove' }).click();
    await expect(row).toHaveCount(0);
  } finally {
    await page.getByRole('button', { name: 'Simple', exact: true }).click().catch(() => {});
    hook.close();
  }
});

// REQ: FLT-010 (T9.7) — schedules from the UI: a bad window is explained, a good one saved;
// a group follows it (on now), then both are undone.
test('flt_010 schedules are edited from the UI', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/groups');
  const sched = page.getByTestId('editor-schedule');
  await sched.getByRole('button', { name: 'Add schedule' }).click();
  await page.getByRole('textbox', { name: 'Name', exact: true }).fill('ui-bedtime');
  const windows = page.getByRole('textbox', { name: 'Windows (one per line)' });
  await windows.fill('sometimes');
  await page.getByRole('button', { name: 'Check' }).click();
  await expect(page.getByRole('alert')).toContainText('weekdays 21:00-07:00');
  await windows.fill('daily 00:00-24:00');
  await page.getByRole('button', { name: 'Check' }).click();
  await expect(page.getByTestId('entry-preview')).toBeVisible();
  await page.getByRole('button', { name: 'Apply' }).click();
  const row = sched.getByTestId('entry-row').filter({ hasText: 'ui-bedtime' });
  await expect(row).toContainText('block_all: daily 00:00-24:00');

  // The test-only group follows it (an override of the files' group).
  await page.reload();
  const groups = page.getByTestId('editor-group');
  const g = groups.getByTestId('entry-row').filter({ hasText: 'ipv6only' });
  await g.getByRole('button', { name: 'Edit' }).click();
  await page.getByRole('group', { name: 'Schedules' }).getByLabel('ui-bedtime').check();
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await page.getByRole('button', { name: 'Apply' }).click();
  const card = page.getByTestId('group-card').filter({ hasText: 'ipv6only' });
  await expect(async () => {
    await page.reload();
    await expect(card.getByTestId('group-schedules')).toContainText('on now', { timeout: 2000 });
  }).toPass({ timeout: 30_000 });

  await g.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(g).toContainText('config file');
  await row.getByRole('button', { name: 'Remove' }).click();
  await expect(row).toHaveCount(0);
});

// REQ: DNS-014 (review 01 q1) — the per-client rate limit is adjusted from Settings → System
// (checked first, then applied) and reverted to the config file's.
test('dns_014 the rate limit is adjusted from the UI and reverted', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/settings?tab=queries');
  const editor = page.getByTestId('editor-ratelimit');
  const row = editor.getByTestId('entry-row');
  await expect(row).toContainText('config file');
  await expect(row).toContainText('1000 queries per 60 s');
  await expect(editor.getByRole('button', { name: 'Add rate limit' })).toHaveCount(0);
  await expect(row.getByRole('button', { name: 'Remove' })).toHaveCount(0);

  await row.getByRole('button', { name: 'Edit' }).click();
  const queries = page.getByRole('spinbutton', { name: 'Queries allowed per window' });
  await queries.fill('0');
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('queries');
  // The refusal above is expected: not a page problem.
  for (let i = problems.length - 1; i >= 0; i--) if (problems[i].includes('status of 422')) problems.splice(i, 1);
  await queries.fill('5000');
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).toContainText('count starts over');
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(row).toContainText('5000 queries per 60 s');
  await expect(row).toContainText('overrides the file');

  await row.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(row).toContainText('config file');
  await expect(row).toContainText('1000 queries per 60 s');
});

// REQ: UPS-007 (T9.25) — a group's upstream servers are chosen in the Groups editor.
test('ups_007 a group picks its upstream group from the UI', async () => {
  await page.goto('/#/groups');
  const g = page.getByTestId('editor-group').getByTestId('entry-row').filter({ hasText: 'ipv6only' });
  await g.getByRole('button', { name: 'Edit' }).click();
  await page.getByLabel('Upstream servers').selectOption('router');
  await page.getByRole('button', { name: 'Check' }).click();
  await page.getByRole('button', { name: 'Apply' }).click();
  const card = page.getByTestId('group-card').filter({ hasText: 'ipv6only' });
  await expect(async () => {
    await page.reload();
    await expect(card.getByTestId('group-upstreams')).toContainText('router', { timeout: 2000 });
  }).toPass({ timeout: 30_000 });
  await g.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(g).toContainText('config file');
});

// REQ: OBS-022 (T12.1) — Settings → System keeps a name out of the log: it's still answered,
// but only the other name is logged; then back to the file's (nothing excluded). Near the end:
// its names get cached (the cache test counts what's cached).
test('obs_022 exclusions from Settings', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/settings?tab=queries');
  const editor = page.getByTestId('editor-exclusions');
  const row = editor.getByTestId('entry-row');
  await expect(row).toContainText('nothing excluded');
  await row.getByRole('button', { name: 'Edit' }).click();
  await page.getByRole('textbox', { name: 'Names', exact: true }).fill('quiet.cache.e2e.test');
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).toBeVisible();
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(row).toContainText('1 names, 0 devices');
  await expect(row).toContainText('overrides the file');
  expect(await query('quiet.cache.e2e.test')).toBe(0);
  expect(await query('loud.cache.e2e.test')).toBe(0);
  const logged = async () =>
    ((await (await page.request.get('/api/v1/queries?name=.cache.e2e.test&from=-10m')).json()).items as { name: string }[]).map(
      (r) => r.name,
    );
  await expect.poll(logged, { timeout: 20_000 }).toContain('loud.cache.e2e.test');
  expect(await logged()).not.toContain('quiet.cache.e2e.test');
  await row.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(row).toContainText('nothing excluded');
  await expect(row).toContainText('config file');
});

// REQ: OBS-024 (T13.1) — "What would this have done?" on a quick block rule counts the queries
// this test makes (nothing is saved); Settings → System → Change simulation turns
// plans_by_default on, and it's reverted to the file.
test('obs_024 simulate a quick rule, and the simulation settings', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  for (let i = 0; i < 7; i++) expect(await query('sim.cache.e2e.test')).toBe(0);
  const logged = async () =>
    ((await (await page.request.get('/api/v1/queries?name=sim.cache.e2e.test&match=exact&from=-10m')).json()).items as unknown[])
      .length;
  await expect.poll(logged, { timeout: 20_000 }).toBe(7);
  await page.goto('/#/rules');
  const form = page.getByTestId('quick-rule-form');
  await form.getByRole('button', { name: 'Block' }).click();
  await form.getByRole('textbox', { name: 'Domain' }).fill('sim.cache.e2e.test');
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('everyone');
  await form.getByTestId('simulate-button').click();
  const card = form.getByTestId('simulation-card');
  await expect(card).toBeVisible({ timeout: 30_000 });
  await expect(card.getByTestId('sim-newlyBlocked').locator('.num')).toHaveText('7');
  await expect(card.getByTestId('sim-newlyAllowed').locator('.num')).toHaveText('0');
  await expect(card).toContainText('sim.cache.e2e.test');
  await expect(card).toContainText('quick rule: sim.cache.e2e.test');
  // Only a preview: DNS still answers it.
  expect(await query('sim.cache.e2e.test')).toBe(0);

  await page.goto('/#/settings?tab=queries');
  const editor = page.getByTestId('editor-simulate');
  const row = editor.getByTestId('entry-row');
  await expect(row).toContainText('simulate when asked');
  await row.getByRole('button', { name: 'Edit' }).click();
  const box = page.getByRole('switch', { name: "Agents' plans simulate by default" });
  await box.check();
  await expect(box).toBeChecked();
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).toContainText('next simulation');
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(row).toContainText('always simulate');
  await expect(row).toContainText('overrides the file');
  await row.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(row).toContainText('simulate when asked');
  await expect(row).toContainText('config file');
});

// REQ: CLU-013 (T13.2) — Settings → Cluster → Staged rollouts: pick a node as a canary (the
// sentence says who gets changes first), apply it, and revert to the file. The cluster view is
// an example (this server runs alone); the settings are this server's own.
test('clu_013 staged rollouts: pick a canary in Settings', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const node = (o: Record<string, unknown>) => ({
    ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.4.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, restarts: 0, ...o,
  });
  await page.route('**/api/v1/cluster', (route) =>
    route.fulfill({
      json: {
        enabled: true, clusterId: 'c1', name: 'home', thisNode: 'aaaa1111', newestConfigSeq: 9, healthy: true, checks: [],
        events: [], conflicts: [], authority: 'api',
        nodes: [
          node({ nodeId: 'aaaa1111', site: 'k8s', role: 'primary', thisNode: true, link: 'self' }),
          node({ nodeId: 'bbbb2222', site: 'pi' }),
        ],
      },
    }),
  );
  await page.goto('/#/settings?tab=cluster');
  const editor = page.getByTestId('editor-rollout');
  const row = editor.getByTestId('entry-row');
  await expect(row).toContainText('off: changes reach every node at once');
  await row.getByRole('button', { name: 'Edit' }).click();
  const pi = page.getByRole('checkbox', { name: 'pi (bbbb2222)' });
  await pi.check();
  await expect(page.getByTestId('editor-note')).toContainText('Changes reach pi (bbbb2222) (and the primary) first');
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.getByTestId('entry-preview')).toBeVisible();
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(row).toContainText('1 canary entry');
  await expect(row).toContainText('overrides the file');
  const entries = await (await page.request.get('/api/v1/config/entries?kind=rollout')).json();
  expect(JSON.stringify(entries)).toContain('bbbb2222');
  await row.getByRole('button', { name: 'Revert to the file' }).click();
  await expect(row).toContainText('off: changes reach every node at once');
  await page.unroute('**/api/v1/cluster');
});

// REQ: CLU-013 — the Cluster page: a pin banner (what's held back; Unpin), the kept versions
// with Pin (a dry run lists the changes first), and a version baking (canaries, time left, the
// guard's readings; dashed canaries in the topology). The data is an example.
test('clu_013 the cluster page shows the pin, the versions, and the bake', async () => {
  await page.setViewportSize({ width: 1280, height: 900 });
  const node = (o: Record<string, unknown>) => ({
    ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.4.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, restarts: 0, ...o,
  });
  let baking = false;
  const view = () => ({
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'aaaa1111', newestConfigSeq: 12, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'api',
    nodes: [
      node({ nodeId: 'aaaa1111', site: 'k8s', role: 'primary', thisNode: true, link: 'self', configSeq: 12 }),
      node({ nodeId: 'bbbb2222', site: 'canary-box', configSeq: baking ? 12 : 11 }),
      node({ nodeId: 'cccc3333', site: 'pi', configSeq: 11 }),
    ],
    rollout: baking
      ? { stage: 'canary', version: '1.12', canaries: ['bbbb2222'] }
      : { stage: 'pinned', pinned: { to: '1.10', since: '2026-10-10T12:00:00Z', by: 'the guard', reason: 'SERVFAIL 28.0% on the canaries' } },
  });
  const pinned = {
    fromPrimary: true, canaries: ['site:canary-box'], bakeSecs: 300, stable: '1.11', stage: 'pinned', nodes: [],
    pinned: { to: '1.10', since: '2026-10-10T12:00:00Z', by: 'the guard', reason: 'SERVFAIL 28.0% on the canaries during the bake (limit 5.0%)', changes: ['upstream: changed'] },
  };
  const bakingStatus = {
    fromPrimary: true, canaries: ['site:canary-box'], bakeSecs: 300, stable: '1.11', stage: 'canary', version: '1.12',
    started: '2026-10-10T12:00:00Z', bakeEnds: '2026-10-10T12:05:00Z', secondsLeft: 125, rolloutCanaries: ['bbbb2222'],
    readings: { beforePercent: 1.0, afterPercent: 1.2, answers: 640 },
    nodes: [
      { node: 'aaaa1111', site: 'k8s', canary: false, appliedSeq: 12, ready: true, connected: true, servfailPercent: 1.1 },
      { node: 'bbbb2222', site: 'canary-box', canary: true, appliedSeq: 12, ready: true, connected: true, servfailPercent: 1.2 },
      { node: 'cccc3333', site: 'pi', canary: false, appliedSeq: 11, ready: true, connected: true, servfailPercent: 0.9 },
    ],
  };
  const versions = {
    history: 20,
    items: [
      { version: '1.11', created: '2026-10-10T12:00:10Z', by: 'this node\'s configuration', outcome: 'pinned_to', pinnedTo: '1.10', reason: 'the guard', current: true, pinnable: true },
      { version: '1.10', created: '2026-10-10T11:00:00Z', by: 'this node\'s configuration', outcome: 'canary_failed', current: false, pinnable: true, readings: { beforePercent: 1, afterPercent: 28, answers: 900, reason: 'SERVFAIL 28.0%' } },
      { version: '1.9', created: '2026-10-10T10:00:00Z', by: 'this node\'s configuration', outcome: 'canary_promoted', current: false, pinnable: true },
    ],
  };
  const pinCalls: string[] = [];
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: view() }));
  await page.route('**/api/v1/cluster/rollout', (route) => route.fulfill({ json: baking ? bakingStatus : pinned }));
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: versions }));
  await page.route('**/api/v1/cluster/versions/*/pin**', (route) => {
    const dry = route.request().url().includes('dryRun=true');
    pinCalls.push(`${route.request().url().split('/api/v1/')[1]} ${route.request().postData()}`);
    return route.fulfill({
      json: { done: dry ? 'would pin the cluster to version 1.9' : 'pinned to version 1.9 (published as 13)', dryRun: dry, changes: ['list: changed'], diff: [], configVersion: 7 },
    });
  });
  // ADR-121 — a pin shows on every tab, and the Rollouts tab says so; the full banner is there.
  await page.goto('/#/cluster');
  await expect(page.getByTestId('pin-note')).toContainText('pinned to version 1.10');
  await expect(page.getByTestId('tab-rollouts')).toContainText('pinned');
  await page.getByTestId('tab-rollouts').click();
  await expect(page).toHaveURL(/#\/cluster\?tab=rollouts$/);
  await expect(page.getByTestId('pin-note')).toHaveCount(0);
  const banner = page.getByTestId('pin-banner');
  await expect(banner).toContainText('pinned to version 1.10');
  await expect(banner).toContainText('the guard');
  await expect(page.getByTestId('pin-changes')).toContainText('upstream: changed');
  await expect(banner.getByTestId('unpin')).toBeVisible();

  const rows = page.getByTestId('version-row');
  await expect(rows).toHaveCount(3);
  await expect(rows.nth(1)).toContainText('failed');
  await rows.nth(2).getByTestId('pin-open').click();
  const form = page.getByTestId('pin-form');
  await form.getByRole('textbox', { name: 'Reason' }).fill('e2e: back to 1.9');
  await form.getByTestId('pin-check').click();
  await expect(form.getByTestId('pin-preview')).toContainText('list: changed');
  await form.getByTestId('pin-confirm').click();
  await expect(page.getByTestId('rollout-done')).toContainText('pinned to version 1.9');
  expect(pinCalls[0]).toMatch(/^cluster\/versions\/1\.9\/pin\?dryRun=true .*e2e: back to 1\.9/);
  expect(pinCalls[1]).toMatch(/^cluster\/versions\/1\.9\/pin .*e2e: back to 1\.9/);

  // A version baking: the canaries and the time left, Promote and Abort, dashed in the topology.
  baking = true;
  await page.reload();
  const bake = page.getByTestId('rollout-baking');
  await expect(bake).toContainText('Version 1.12 runs on canary-box and the primary');
  await expect(bake).toContainText('2m left');
  await expect(page.getByTestId('rollout-readings')).toContainText('640 answers');
  await expect(bake.getByTestId('rollout-promote')).toBeVisible();
  await expect(bake.getByTestId('rollout-abort')).toContainText('pin to 1.11');
  await expect(page.getByTestId('pin-banner')).toHaveCount(0);
  await expect(page.getByTestId('tab-rollouts')).toContainText('baking');
  // Arrow keys move between tabs (WAI-ARIA): left from Rollouts is Health, then Nodes.
  await page.getByTestId('tab-rollouts').focus();
  await page.keyboard.press('ArrowLeft');
  await expect(page.getByTestId('tab-health')).toBeFocused();
  await expect(page.getByTestId('tab-health')).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('Home');
  await expect(page).toHaveURL(/tab=nodes$/);
  await expect(page.getByTestId('cluster-topology').locator('.chip.canary')).toHaveCount(2); // the canary and the primary
  await expect(page.locator('#node-id-bbbb2222, #node-bbbb2222').getByTestId('cluster-node-canary')).toBeVisible();
  for (const p of ['**/api/v1/cluster', '**/api/v1/cluster/rollout', '**/api/v1/cluster/versions', '**/api/v1/cluster/versions/*/pin**'])
    await page.unroute(p);
});

// REQ: OBS-025 (T13.3) — a "device" (its own loopback address) that asks Roku's names shows
// as a Roku player on Clients, with the evidence, and the naming form suggests the name.
test('obs_025 a device that talks to roku.com looks like a Roku player', async () => {
  test.setTimeout(120_000);
  await page.setViewportSize({ width: 1280, height: 800 });
  const roku = '127.0.0.77';
  // Their upstream is unreachable in this test: the answers don't matter, the questions do.
  await Promise.all(
    ['api.roku.com', 'time.rokutime.com', 'ads.ravm.tv', 'scribe.roku.com'].map((n) => query(n, 1, 15354, roku).catch(() => -1)),
  );
  // Identities refresh when asked for and over 15 s old (the first right away).
  await page.goto('/#/clients');
  const row = page.getByRole('row').filter({ hasText: roku });
  await expect
    .poll(
      async () => {
        await page.reload();
        const line = await row.getByTestId('identity-line').first().innerText({ timeout: 1_000 }).catch(() => '');
        // On failure, the API's answer shows what went wrong.
        const api = await (await page.request.get(`/api/v1/clients/${roku}/identity`)).text();
        return `${line} | ${api}`;
      },
      { timeout: 90_000, intervals: [2_000] },
    )
    .toContain('Looks like a Roku player');
  await row.getByTestId('identity-line').first().getByRole('button', { name: 'Why?' }).click();
  await expect(row).toContainText('roku.com');
  await row.getByRole('button', { name: roku }).first().click();
  await page.getByRole('menuitem', { name: 'Name this device…' }).click();
  await expect(page.getByRole('textbox', { name: 'device-name' }).or(page.locator('input[name="device-name"]'))).toHaveValue(
    'Roku player',
  );
  await expect(page.getByTestId('identity-suggestion')).toContainText('Roku player');
  await page.keyboard.press('Escape');
});

// REQ: OBS-018 — a list in shadow mode never blocks: its name is answered (by the stub
// upstream) and counted under "Would have blocked"; the list carries a shadow badge.
// Last, because it caches a name (the cache test counts what's cached).
test('obs_018 shadow list and over-blocking', async () => {
  for (let i = 0; i < 2; i++) expect(await query('shadow.cache.e2e.test')).toBe(0);
  await page.goto('/#/lists');
  // The lists table comes first; the "Would have blocked" card also names the list.
  const row = page.locator('tr', { hasText: 'e2e-shadow' }).first();
  // Last in the suite: the earlier config changes can keep the first load busy for a while.
  await expect(row.locator('.badge', { hasText: 'shadow' })).toBeVisible({ timeout: 15_000 });
  // The page reads the counts once; the telemetry thread counts the queries moments later.
  const card = page.getByTestId('shadow-lists');
  await expect(async () => {
    await page.reload();
    await expect(card).toContainText('shadow.cache.e2e.test', { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(card).toContainText('2 queries from 1 device');
  await page.route('**/api/v1/analytics/overblocking*', (route) =>
    route.fulfill({
      json: {
        items: [{ name: 'login.bank.example', lists: ['e2e-block'], devices: 1, retryBursts: 0, allowedAfterBlock: 2, lastSeen: new Date().toISOString() }],
      },
    }),
  );
  await page.reload();
  const ob = page.getByTestId('overblocking');
  await expect(ob).toContainText('login.bank.example');
  await expect(ob).toContainText('e2e-block');
  await page.unroute('**/api/v1/analytics/overblocking*');
});

// REQ: OBS-033 (T14.7) — change markers: a configuration change made through the API is a
// marker on the dashboard's Queries chart whose hover names its version; the Changes toggle
// hides it; Settings → System lists it; the "Note…" form adds a marker that names its author.
// Notes are checked and append-only.
test('obs_033 change markers', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  const h = { 'x-csrf-token': csrf };
  const put = await r.put('/api/v1/records/marker.e2e.test', { headers: h, data: { records: [{ type: 'A', value: '192.0.2.33' }] } });
  expect(put.status()).toBe(200);
  const seq = (await put.json()).configVersion as number;
  const applied = `configuration ${seq} applied`;
  await expect
    .poll(async () => ((await (await r.get('/api/v1/annotations?kinds=config.applied')).json()).items as { summary: string }[]).map((a) => a.summary), {
      timeout: 15_000,
    })
    .toContainEqual(expect.stringContaining(applied));

  await page.goto('/#/');
  const chart = page.getByTestId('dashboard-chart');
  const marker = chart.getByTestId('chart-markers').getByRole('button', { name: new RegExp(applied) });
  await expect(marker).toBeVisible({ timeout: 20_000 });
  await marker.hover();
  await expect(chart.getByTestId('marker-tip')).toContainText(applied);
  await expect(chart.getByTestId('marker-tip')).toContainText('admin');
  // The toggle hides every marker (and is remembered).
  await page.getByTestId('changes-toggle').uncheck();
  await expect(chart.getByTestId('chart-markers')).toHaveCount(0);
  await page.reload();
  await expect(page.getByTestId('changes-toggle')).not.toBeChecked();
  await page.getByTestId('changes-toggle').check();
  await expect(marker).toBeVisible();

  // Settings → System lists it, with who.
  await page.goto('/#/settings?tab=system');
  const list = page.getByTestId('changes-list');
  await expect(list).toContainText(applied);
  await expect(list.getByRole('row').filter({ hasText: applied })).toContainText('admin');

  // A note from the dashboard: a marker of its own that names its author.
  await page.goto('/#/');
  await page.getByTestId('note-open').click();
  await page.getByTestId('note-text').fill('moved the access point to the hallway');
  await page.getByRole('button', { name: 'Add note' }).click();
  const note = chart.getByTestId('chart-markers').getByRole('button', { name: /moved the access point to the hallway \(admin\)/ });
  await expect(note).toBeVisible();
  await note.hover();
  await expect(chart.getByTestId('marker-tip')).toContainText('admin');

  // Checked and append-only (API).
  const long = await r.post('/api/v1/annotations', { headers: h, data: { text: 'x'.repeat(201) } });
  expect(long.status()).toBe(422);
  expect((await long.json()).code).toBe('annotation_text');
  const ahead = await r.post('/api/v1/annotations', { headers: h, data: { text: 'later', time: new Date(Date.now() + 3_600_000).toISOString() } });
  expect(ahead.status()).toBe(422);
  expect((await ahead.json()).code).toBe('annotation_time');
  for (const m of ['put', 'delete'] as const) {
    const res = await r[m]('/api/v1/annotations', { headers: h });
    expect(res.status(), m).toBe(405);
  }
  const audit = (await (await r.get('/api/v1/audit?action=annotation.note')).json()).items;
  expect(audit[0]).toMatchObject({ action: 'annotation.note', actor: 'admin' });
  // The refusals above are expected: not page problems.
  for (let i = problems.length - 1; i >= 0; i--) if (/status of 4(05|22)/.test(problems[i])) problems.splice(i, 1);
  expect((await r.delete('/api/v1/records/marker.e2e.test', { headers: h })).status()).toBe(200);
});

// REQ: OBS-027 (T14.1) — "Who spent it?": the card's link opens Analyze → Error budget with the
// real server's numbers; then a stubbed attribution: the bars, a row's link to the query log
// filtered to its bad answers, the table view, and the partial-node note.
test('obs_027 budget attribution', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await page.getByTestId('slo-who-availability').click();
  await expect(page).toHaveURL(/#\/analyze\?.*tab=budget/);
  const tab = page.getByTestId('budget-attribution');
  await expect(tab.getByTestId('budget-summary')).toContainText('bad of');
  const row = (key: string, bad: number, exact: boolean) => ({ key, bad, sharePct: Math.round((bad / 13) * 1000) / 10, exact, ...(exact ? {} : { errorMax: 0 }) });
  await page.route('**/api/v1/stats/slo/attribution*', (route) =>
    route.fulfill({
      json: {
        objective: 'availability', from: '2026-09-16T00:00:00.000Z', to: '2026-10-16T00:00:00.000Z', step: 'day',
        budget: { targetPct: 99.9, answered: 10000, allowedBad: 10, bad: 13, remainingPct: -30 },
        timeline: [
          { start: '2026-10-14T00:00:00.000Z', startUnixSeconds: 1792022400, node: 'pi', answered: 5000, bad: 10, budgetSpentPct: 100 },
          { start: '2026-10-15T00:00:00.000Z', startUnixSeconds: 1792108800, node: 'pi', answered: 5000, bad: 3, budgetSpentPct: 30 },
        ],
        byClient: [{ ...row('192.168.10.185', 10, false), name: 'PaimonLaptop' }, row('192.168.10.20', 3, false)],
        byName: [row('247.73.85.170.in-addr.arpa', 10, false)],
        byStatus: [row('refreshed', 10, true), row('forwarded', 3, true)],
        byUpstream: [row('none', 10, true), row('quad9-2', 3, true)],
        byRcode: [row('SERVFAIL', 13, true)],
        byNode: [row('pi', 13, true)],
        coverage: { topListsFromHours: 720, approximate: true, partialNodes: ['old-pod'] },
      },
    }),
  );
  await page.reload();
  await expect(tab.getByTestId('budget-summary')).toContainText('overspent');
  await expect(tab.getByTestId('partial-nodes')).toContainText('old-pod');
  const clients = tab.getByTestId('by-client');
  await expect(clients).toContainText('PaimonLaptop (192.168.10.185)');
  await expect(tab.getByTestId('by-upstream')).toContainText('none');
  await clients.getByRole('button', { name: 'Table' }).click();
  await expect(clients.getByRole('table')).toContainText('76.9%');
  await clients.getByRole('link', { name: /PaimonLaptop/ }).click();
  await expect(page).toHaveURL(/#\/queries\?.*client=192\.168\.10\.185/);
  await expect(page).toHaveURL(/rcode=SERVFAIL/);
  await page.unroute('**/api/v1/stats/slo/attribution*');
});

// REQ: OBS-029 (T14.3) — the heatmap: the network grid from the real server; then a stubbed
// device whose first hour was below the list: the keyboard moves the focus and the tooltip
// says so, the typical week averages, the table view toggles, and a cell opens the query log.
test('obs_029 heatmap', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/heatmap');
  await expect(page.getByRole('heading', { name: /^Heatmap/ })).toBeVisible();
  await expect(page.getByTestId('heatmap-canvas')).toBeVisible();
  const day = new Date();
  day.setHours(0, 0, 0, 0);
  const day0 = Math.floor(day.getTime() / 1000) - 86_400;
  const starts = Array.from({ length: 48 }, (_, i) => day0 + i * 3600);
  await page.route('**/api/v1/stats/heatmap*', (route) =>
    route.fulfill({
      json: {
        from: new Date(day0 * 1000).toISOString(), to: new Date((day0 + 48 * 3600) * 1000).toISOString(),
        grain: 'hour', slotSeconds: 3600, kind: 'client', key: '192.168.2.14', measure: 'queries',
        starts, values: starts.map((_, i) => (i === 0 ? 0 : 100 + i)), covered: starts.map((_, i) => i !== 0),
        precision: 'topList',
      },
    }),
  );
  await page.getByRole('button', { name: 'Device', exact: true }).click();
  await page.getByTestId('heatmap-key').fill('192.168.2.14');
  await page.getByRole('button', { name: 'Show', exact: true }).click();
  const canvas = page.getByTestId('heatmap-canvas');
  await expect(canvas).toBeVisible();
  await canvas.focus();
  await page.keyboard.press('ArrowRight');
  await expect(page.getByTestId('heatmap-tip')).toContainText('101 queries');
  await page.keyboard.press('ArrowLeft');
  await expect(page.getByTestId('heatmap-tip')).toContainText("below this hour's top list");
  // A typical week: each weekday's hour is the mean of its days (one day each here).
  await page.getByTestId('heatmap-fold').check();
  await canvas.focus();
  // The first day's weekday row (Monday first), then its second hour.
  const weekday = (new Date(day0 * 1000).getDay() + 6) % 7;
  for (let i = 0; i < weekday; i++) await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowRight');
  await expect(page.getByTestId('heatmap-tip')).toContainText('101 queries on average over 1 day');
  await page.getByTestId('heatmap-fold').uncheck();
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  await expect(page.getByTestId('heatmap-table')).toContainText('125');
  await page.getByRole('button', { name: 'Grid', exact: true }).click();
  // Two days fill the window's height (rows up to 64 px), not 26 px rows.
  expect((await canvas.boundingBox())!.height).toBeGreaterThan(130);
  // A link to the page it's on (or Back) changes what it shows.
  await page.goto('/#/heatmap?kind=client&key=192.168.2.14&window=30d');
  await expect(page.getByRole('button', { name: '30 d', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByTestId('heatmap-key')).toHaveValue('192.168.2.14');
  await canvas.click({ position: { x: 112, y: 26 } });
  await expect(page).toHaveURL(/#\/queries\?.*client=192\.168\.2\.14/);
  await page.unroute('**/api/v1/stats/heatmap*');
});

// REQ: OBS-029 — a refused grain doesn't loop: hiding the grid after an error once flipped the
// grain to hours (its width read 0), which succeeded, showed the grid, flipped back and failed
// again, endlessly. Now one request, the error alone, and the prompt comes back for a device.
test('obs_029 heatmap error does not loop', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const grains: string[] = [];
  await page.route('**/api/v1/stats/heatmap*', (route) => {
    const grain = new URL(route.request().url()).searchParams.get('grain') ?? '';
    grains.push(grain);
    if (grain === 'minute') {
      return route.fulfill({ status: 422, json: { type: 'about:blank', title: 'too many slots', status: 422, detail: 'too many slots', code: 'heatmap_window' } });
    }
    return route.fulfill({
      json: { from: new Date().toISOString(), to: new Date().toISOString(), grain, slotSeconds: grain === 'hour' ? 3600 : 900, kind: 'network', measure: 'queries', starts: [], values: [], precision: 'exact' },
    });
  });
  await page.goto('/#/heatmap?grain=minute');
  await expect(page.getByRole('alert')).toBeVisible();
  await page.waitForTimeout(1000);
  expect(grains).toEqual(['minute']);
  await expect(page.getByText('Loading…')).toHaveCount(0);
  await page.getByRole('button', { name: 'Device', exact: true }).click();
  await expect(page.getByText('Enter one above.')).toBeVisible();
  await expect(page.getByRole('alert')).toHaveCount(0);
  await page.unroute('**/api/v1/stats/heatmap*');
  // The refusal above is expected: not a page problem.
  for (let i = problems.length - 1; i >= 0; i--) if (problems[i].includes('status of 422')) problems.splice(i, 1);
});

// REQ: OBS-030 (T14.4) — the latency heatmap: the Dashboard's tab draws the grid from the real
// server; then stubbed bands and one exemplar: the dot opens its query by trace ID, the
// objective's line is named, and the table view toggles.
test('obs_030 latency heatmap', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await page.getByTestId('time-heatmap-tab').click();
  const lh = page.getByTestId('latency-heatmap');
  await expect(lh.getByTestId('latency-heatmap-canvas')).toBeVisible();
  const now = Math.floor(Date.now() / 1000);
  const start = now - (now % 60) - 120;
  const row = (i: number, n: number) => Array.from({ length: 17 }, (_, j) => (j === i ? n : 0));
  await page.route('**/api/v1/stats/latency/heatmap*', (route) =>
    route.fulfill({
      json: {
        from: new Date((start - 3600) * 1000).toISOString(), to: new Date(now * 1000).toISOString(), step: 'minute', by: 'path',
        boundsUs: [50, 100, 250, 500, 1000, 2500, 5000, 10000, 25000, 50000, 100000, 250000, 500000, 1000000, 2500000, 5000000],
        starts: [start, start + 60, start + 120],
        series: { cache: [row(0, 900), row(0, 880), row(0, 910)], upstream: [row(9, 90), row(12, 10), row(9, 85)] },
        partial: false,
      },
    }),
  );
  const trace = '0123456789abcdef0123456789abcdef';
  await page.route('**/api/v1/stats/latency/exemplars*', (route) =>
    route.fulfill({
      json: {
        items: [{ traceId: trace, time: new Date((start + 60) * 1000).toISOString(), tsUnixMicros: (start + 61) * 1_000_000, latencyUs: 400000, path: 'upstream', upstream: 'quad9-1' }],
      },
    }),
  );
  await lh.getByRole('button', { name: '1 h', exact: true }).click();
  await expect(lh).toContainText('the latency objective (250 ms)');
  await lh.getByRole('button', { name: 'Table', exact: true }).click();
  await expect(lh.getByTestId('latency-heatmap-table')).toContainText('900');
  await lh.getByRole('button', { name: 'Grid', exact: true }).click();
  const dot = lh.getByTestId('exemplar');
  await expect(dot).toHaveCount(1);
  await expect(dot).toHaveAttribute('aria-label', /400 ms upstream via quad9-1/);
  await dot.click();
  await expect(page).toHaveURL(new RegExp(`#/queries\\?trace=${trace}`));
  await page.unroute('**/api/v1/stats/latency/heatmap*');
  await page.unroute('**/api/v1/stats/latency/exemplars*');
  await page.goto('/#/');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
});

// REQ: OBS-032 (T14.6) — the query flow: the real server's answer draws; then a stubbed flow:
// four stages; the layout's invariants on the drawn SVG (each full column's nodes add up to
// the total on one scale, nodes don't overlap, bands stay within their nodes); a band's hover
// shows its share; `blocked` opens Lists; small nodes fold; the table view; the phone layout
// stacks; a device's truncated read is said.
test('obs_032 flow', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/flow');
  await expect(page.getByRole('heading', { name: /^Flow/ })).toBeVisible();
  await expect(page.getByTestId('flow')).not.toContainText('Loading');
  const node = (id: string, stage: string, name: string, count: number, deadEnd = 0) => ({ id, stage, name, count, deadEnd });
  const link = (source: string, target: string, count: number, failure = false) => ({ source, target, count, failure });
  const flow = (client?: string, truncated = false) => ({
    from: new Date(Date.now() - 3_600_000).toISOString(), to: new Date().toISOString(), client,
    source: client ? 'querylog' : 'buckets', total: 1000, partial: false, truncated,
    nodes: [
      node('group:default', 'group', 'default', 630), node('group:kids', 'group', 'kids', 368), node('group:guests', 'group', 'guests', 2),
      node('status:cached', 'status', 'cached', 500), node('status:forwarded', 'status', 'forwarded', 250),
      node('status:blocked', 'status', 'blocked', 200), node('status:servfail', 'status', 'servfail', 40), node('status:dropped', 'status', 'dropped', 10, 10),
      node('upstream:quad9-1', 'upstream', 'quad9-1', 200), node('upstream:quad9-2', 'upstream', 'quad9-2', 90),
      node('rcode:NOERROR', 'rcode', 'NOERROR', 750), node('rcode:NXDOMAIN', 'rcode', 'NXDOMAIN', 200), node('rcode:SERVFAIL', 'rcode', 'SERVFAIL', 40),
    ],
    links: [
      link('group:default', 'status:cached', 400), link('group:kids', 'status:cached', 100), link('group:default', 'status:forwarded', 80),
      link('group:kids', 'status:forwarded', 168), link('group:guests', 'status:forwarded', 2), link('group:kids', 'status:blocked', 100),
      link('group:default', 'status:blocked', 100), link('group:default', 'status:servfail', 40, true), link('group:default', 'status:dropped', 10),
      link('status:cached', 'rcode:NOERROR', 500), link('status:blocked', 'rcode:NXDOMAIN', 200),
      link('status:forwarded', 'upstream:quad9-1', 160), link('status:forwarded', 'upstream:quad9-2', 90), link('status:servfail', 'upstream:quad9-1', 40),
      link('upstream:quad9-1', 'rcode:NOERROR', 160), link('upstream:quad9-1', 'rcode:SERVFAIL', 40, true), link('upstream:quad9-2', 'rcode:NOERROR', 90),
    ],
  });
  await page.route('**/api/v1/stats/flow*', (route) => {
    const client = new URL(route.request().url()).searchParams.get('client') ?? undefined;
    return route.fulfill({ json: flow(client, !!client) });
  });
  await page.getByRole('button', { name: '6 h', exact: true }).click();
  const svg = page.getByTestId('flow-svg');
  await expect(svg).toBeVisible();
  await expect(page.getByTestId('flow')).toContainText('1,000 answers');
  const nodes = () =>
    svg.getByTestId('flow-node').evaluateAll((els) =>
      els.map((e) => ({ id: e.dataset.id ?? '', col: Number(e.dataset.col), x: Number(e.dataset.x), y: Number(e.dataset.y), w: Number(e.dataset.w), h: Number(e.dataset.h) })),
    );
  let ns = await nodes();
  expect(new Set(ns.map((n) => n.col))).toEqual(new Set([0, 1, 2, 3]));
  // guests (0.2 %) folds into "other": one small node in its stage stays itself.
  expect(ns.some((n) => n.id === 'group:guests')).toBe(true);
  const scale = Number(await svg.getAttribute('data-scale'));
  for (const col of [0, 1]) {
    const sum = ns.filter((n) => n.col === col).reduce((a, n) => a + n.h, 0);
    expect(Math.abs(sum - 1000 * scale)).toBeLessThan(0.01);
  }
  for (const col of [0, 1, 2, 3]) {
    const c = ns.filter((n) => n.col === col).sort((a, b) => a.y - b.y);
    for (let i = 1; i < c.length; i++) expect(c[i].y).toBeGreaterThanOrEqual(c[i - 1].y + c[i - 1].h - 0.01);
  }
  // The upstreams sit level with what feeds them (forwarded, servfail), not at the top; and the
  // diagram takes the window's height (800 px here), not the 320 px minimum.
  const fwd = ns.find((n) => n.id === 'status:forwarded')!;
  expect(Math.min(...ns.filter((n) => n.col === 2).map((n) => n.y))).toBeGreaterThanOrEqual(fwd.y - 0.01);
  expect(Number(await svg.getAttribute('height'))).toBeGreaterThan(340);
  const links = await svg.getByTestId('flow-link').evaluateAll((els) =>
    els.map((e) => ({ s: e.dataset.source ?? '', t: e.dataset.target ?? '', w: Number(e.dataset.width), y0: Number(e.dataset.y0), y1: Number(e.dataset.y1) })),
  );
  expect(links.length).toBe(17);
  const byId = new Map(ns.map((n) => [n.id, n]));
  for (const l of links) {
    const s = byId.get(l.s)!;
    const t = byId.get(l.t)!;
    expect(l.y0 - l.w / 2).toBeGreaterThanOrEqual(s.y - 0.01);
    expect(l.y0 + l.w / 2).toBeLessThanOrEqual(s.y + s.h + 0.01);
    expect(l.y1 - l.w / 2).toBeGreaterThanOrEqual(t.y - 0.01);
    expect(l.y1 + l.w / 2).toBeLessThanOrEqual(t.y + t.h + 0.01);
  }
  // A band's share: of every answer and of its source.
  await svg.locator('[data-source="upstream:quad9-1"][data-target="rcode:SERVFAIL"]').focus();
  await expect(page.getByTestId('flow-tip')).toContainText('quad9-1 → SERVFAIL: 40 (4.0 % of all · 20.0 % of quad9-1)');
  // Show small keeps everything; a link opens the page behind a node.
  await page.getByTestId('flow-small').check();
  ns = await nodes();
  expect(ns.length).toBe(13);
  // A click on a band shows its tip without focusing it (no focus box, the tip stays put).
  const band = svg.locator('[data-source="upstream:quad9-1"][data-target="rcode:SERVFAIL"]');
  await band.evaluate((el) => (el as SVGElement).blur());
  const pt = await band.evaluate((el) => {
    const p = el as SVGPathElement;
    const q = p.getPointAtLength(p.getTotalLength() / 2);
    const m = p.getScreenCTM()!;
    return { x: q.x * m.a + m.e, y: q.y * m.d + m.f };
  });
  await page.mouse.click(pt.x, pt.y);
  await expect(page.getByTestId('flow-tip')).toBeVisible();
  expect(await page.evaluate(() => document.activeElement?.getAttribute('data-testid'))).not.toBe('flow-link');
  // Live says when it last read the numbers.
  await expect(page.getByTestId('flow-updated')).toHaveCount(0);
  await page.getByTestId('flow-live').check();
  await expect(page.getByTestId('flow-updated')).toContainText('every 15 s');
  await page.getByTestId('flow-live').uncheck();
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  await expect(page.getByTestId('flow-table')).toContainText('Upstream quad9-1');
  await expect(page.getByTestId('flow-table').locator('tr.fail')).toHaveCount(2);
  await page.getByRole('button', { name: 'Diagram', exact: true }).click();
  // A link to the page it's on (or Back) changes what it shows.
  await page.goto('/#/flow?window=24h');
  await expect(page.getByRole('button', { name: '24 h', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(svg).toBeVisible();
  await svg.locator('[data-id="status:blocked"]').click();
  await expect(page).toHaveURL(/#\/lists/);
  // The phone layout: stages top to bottom.
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/#/flow');
  await expect(page.getByTestId('flow-svg')).toHaveAttribute('data-vertical', '1');
  ns = await nodes();
  expect(new Set(ns.filter((n) => n.col === 0).map((n) => n.y)).size).toBe(1);
  expect(Math.max(...ns.filter((n) => n.col === 3).map((n) => n.y))).toBeGreaterThan(ns[0].y);
  // A device: from the query log; a capped read is said.
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.getByRole('button', { name: 'Device', exact: true }).click();
  await page.getByTestId('flow-client').fill('192.168.2.14');
  await page.getByRole('button', { name: 'Show', exact: true }).click();
  await expect(page.getByTestId('flow')).toContainText('from the query log');
  await expect(page.getByTestId('flow-truncated')).toBeVisible();
  await page.unroute('**/api/v1/stats/flow*');
});

// REQ: OBS-028 (ADR-128, ADR-219) — Cluster → Compare: the tab says a node is odd, the odd cell is
// outlined with its finding, a smaller base is a grey note, the table shows the intervals, a
// phone shows one metric at a time, and one node has nothing to compare.
test('obs_028 node compare', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const member = (nodeId: string, site: string, o: Record<string, unknown> = {}) => ({
    nodeId, site, ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.5.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, ...o,
  });
  const view = {
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-a', newestConfigSeq: 9, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'primary',
    nodes: [member('id-a', 'a', { role: 'primary', thisNode: true, link: 'self', rttMs: null }), member('id-b', 'b'), member('id-c', 'c')],
  };
  const series = (v: number) => ({
    start: [0, 360, 720], servfailPct: [v, v, null], slowPct: [0, 0, 0], fromCachePct: [60, 61, 62], upstreamFailPct: [1, 1, 1],
    qps: [20, 21, 22], p99Us: [4000, 4100, null],
  });
  const numbers = (id: string, label: string, servfail: number, o: Record<string, unknown> = {}) => ({
    nodeId: id, label, thisNode: id === 'id-a', answered: 2_880_000, servfail: 0, slow: 0, fromCache: 0, upstreamQueries: 1000,
    upstreamFailures: 10, qps: 33.3, servfailPct: servfail, slowPct: 0, fromCachePct: 61, upstreamFailPct: 1,
    intervals: { servfailPct: [servfail - 0.05, servfail + 0.05] }, p50Us: 900, p99Us: 4100, series: series(servfail), ...o,
  });
  // REQ: OBS-028 (ADR-219) — two nodes: a difference is `differs`, never `odd`.
  const pair = {
    from: new Date(Date.now() - 86_400_000).toISOString(), to: new Date().toISOString(), step: 'minute', partial: false, slowMs: 250,
    nodes: [numbers('id-a', 'a', 0.05), numbers('id-b', 'b', 0.4)],
    findings: [
      { metric: 'servfailPct', nodeId: 'id-b', label: 'b', level: 'differs', observed: 0.4, others: 0.05, spread: 0.074,
        detail: 'b SERVFAIL share is 0.40 %, higher than a\'s 0.050 % (with two nodes, a difference like this usually follows which clients each node serves, not a fault)' },
    ],
  };
  let two = false;
  const compare = (single = false) => two ? pair : ({
    from: new Date(Date.now() - 86_400_000).toISOString(), to: new Date().toISOString(), step: 'minute', partial: false,
    nodes: single ? [numbers('id-a', 'a', 0.05)] : [numbers('id-a', 'a', 0.05), numbers('id-b', 'b', 0.3, { answered: 38_000 }), numbers('id-c', 'c', 0.75)],
    findings: single
      ? []
      : [
          { metric: 'servfailPct', nodeId: 'id-c', label: 'c', level: 'odd', observed: 0.75, others: 0.05, spread: 0.074,
            oddSince: '2026-10-16T15:00:00.000Z', detail: 'c SERVFAIL share is 0.75 %, higher than the others\' 0.050 %, since 2026-10-16T15:00:00.000Z' },
          { metric: 'servfailPct', nodeId: 'id-b', label: 'b', level: 'note', observed: 0.3, others: 0.05, spread: 0.074,
            detail: 'same bad count as the others (15 vs 14) on 13 % of the traffic: a smaller base, not more failures' },
        ],
  });
  let single = false;
  const asked: string[] = [];
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: view }));
  await page.route('**/api/v1/cluster/rollout', (route) => route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '0.5.0', stage: 'none', nodes: [] } }));
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  await page.route('**/api/v1/cluster/compare*', (route) => {
    asked.push(new URL(route.request().url()).searchParams.get('from') ?? '');
    return route.fulfill({ json: compare(single) });
  });
  await page.goto('/#/cluster');
  // The tab says so from any tab (in plain colours: ADR-219).
  await expect(page.getByTestId('tab-compare')).toContainText('1 odd');
  await expect(page.getByTestId('tab-compare').locator('.count.alert')).toHaveCount(0);
  await page.getByTestId('tab-compare').click();
  const grid = page.getByTestId('compare-grid');
  await expect(grid).toBeVisible();
  await expect(grid.getByTestId('compare-cell')).toHaveCount(21); // 7 metrics × 3 nodes
  const odd = grid.locator('[data-testid="compare-cell"][data-node="c"][data-metric="servfailPct"]');
  await expect(odd).toHaveClass(/odd/);
  await expect(odd).toContainText('0.75 %');
  await expect(odd.getByTestId('compare-finding')).toContainText('higher than the others');
  await expect(grid.locator('.cell.odd')).toHaveCount(1);
  const note = grid.locator('[data-testid="compare-cell"][data-node="b"][data-metric="servfailPct"]');
  await expect(note).not.toHaveClass(/odd/);
  await expect(note.locator('.finding.note')).toContainText('smaller base');
  // The window is remembered and asked for.
  await page.getByRole('button', { name: '7 d', exact: true }).click();
  await expect.poll(() => asked.at(-1)).toBe('-7d');
  // The table, with the intervals.
  await page.getByTestId('compare-table-toggle').check();
  const table = page.getByTestId('compare-table');
  await expect(table.locator('tbody tr')).toHaveCount(3);
  await expect(table.locator('td.odd')).toHaveCount(1);
  await expect(table.locator('td.odd')).toContainText('0.75 % (0.70–0.80 %)');
  await page.getByTestId('compare-table-toggle').uncheck();
  // A phone: one metric at a time, nodes as cards.
  await page.setViewportSize({ width: 390, height: 800 });
  await expect(page.getByTestId('compare-metric')).toBeVisible();
  await expect(grid.getByTestId('compare-cell')).toHaveCount(3);
  await page.getByTestId('compare-metric').selectOption('p99Us');
  await expect(grid.getByTestId('compare-cell').first()).toHaveAttribute('data-metric', 'p99Us');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
  await page.setViewportSize({ width: 1280, height: 800 });
  // Two nodes: a dashed cell with its finding and a line saying what that means; the tab counts
  // odd nodes only.
  two = true;
  await page.getByRole('button', { name: '6 h', exact: true }).click();
  const differs = grid.locator('[data-testid="compare-cell"][data-node="b"][data-metric="servfailPct"]');
  await expect(differs).toHaveClass(/differs/);
  await expect(differs).not.toHaveClass(/odd/);
  await expect(differs.getByTestId('compare-finding')).toContainText('which clients each node serves');
  await expect(grid.locator('.cell.odd')).toHaveCount(0);
  await expect(page.getByTestId('compare-differs-note')).toBeVisible();
  await expect(page.getByTestId('tab-compare').locator('.count')).toHaveCount(0);
  // The table marks it the same way, never as odd.
  await page.getByTestId('compare-table-toggle').check();
  await expect(page.getByTestId('compare-table').locator('td.differs')).toHaveCount(1);
  await expect(page.getByTestId('compare-table').locator('td.odd')).toHaveCount(0);
  await page.getByTestId('compare-table-toggle').uncheck();
  two = false;
  // One node reporting: nothing to compare.
  single = true;
  await page.getByRole('button', { name: '1 h', exact: true }).click();
  await expect(page.getByTestId('compare-single')).toContainText('One node; nothing to compare');
  await page.getByRole('button', { name: '24 h', exact: true }).click();
  await page.unroute('**/api/v1/cluster');
  await page.unroute('**/api/v1/cluster/rollout');
  await page.unroute('**/api/v1/cluster/versions');
  await page.unroute('**/api/v1/cluster/compare*');
});

// The cluster and comparison the #131 tests read: three nodes (a is this node), the window of the
// last day, and a finding on each of the six metrics.
const cmp131 = (() => {
  const member = (nodeId: string, site: string, o: Record<string, unknown> = {}) => ({
    nodeId, site, ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.5.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, ...o,
  });
  const view = {
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-a', newestConfigSeq: 9, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'primary',
    nodes: [member('id-a', 'a', { role: 'primary', thisNode: true, link: 'self', rttMs: null }), member('id-b', 'b'), member('id-c', 'c', { pod: 'c-pod' })],
  };
  const series = { start: [0, 360], servfailPct: [0.1, 0.1], slowPct: [0, 0], fromCachePct: [60, 60], upstreamFailPct: [1, 1], qps: [20, 20], p99Us: [4000, 4000] };
  const numbers = (id: string, label: string) => ({
    nodeId: id, label, thisNode: id === 'id-a', answered: 2_880_000, servfail: 0, slow: 0, fromCache: 0, upstreamQueries: 1000,
    upstreamFailures: 10, qps: 33.3, servfailPct: 0.1, slowPct: 0, fromCachePct: 61, upstreamFailPct: 1, intervals: {}, p50Us: 900, p99Us: 4100, series,
  });
  const from = '2026-11-29T10:00:00.000Z';
  const to = '2026-11-30T10:00:00.000Z';
  const since = '2026-11-30T03:00:00.000Z';
  const f = (metric: string, nodeId: string, label: string, level: string, observed: number, others: number, o: Record<string, unknown> = {}) => ({
    metric, nodeId, label, level, observed, others, spread: 0.07, detail: `${label} ${metric} is ${observed}`, ...o,
  });
  const compare = {
    from, to, step: 'minute', partial: false, slowMs: 200,
    nodes: [numbers('id-a', 'a'), numbers('id-b', 'b'), numbers('id-c', 'c-pod')],
    findings: [
      f('servfailPct', 'id-c', 'c-pod', 'odd', 0.75, 0.05, { oddSince: since, detail: `c-pod SERVFAIL share is 0.75 %, higher than the others' 0.050 %, since ${since}` }),
      f('slowPct', 'id-b', 'b', 'odd', 2, 0.5),
      f('fromCachePct', 'id-b', 'b', 'odd', 40, 61),
      f('upstreamFailPct', 'id-a', 'a', 'odd', 3, 1),
      f('p99Us', 'id-c', 'c-pod', 'odd', 90_000, 4_600),
      f('p50Us', 'id-a', 'a', 'odd', 2_600, 900),
    ],
  };
  return { view, compare, from, to, since };
})();

// An attribution answer for the #131 tests: one client (named `client`) and one name, or, for a node
// whose lists cover only part of the window, none and the node in `partialNodes`.
const attribution131 = (client = 'test laptop', partial = false) => ({
  objective: 'availability', from: cmp131.since, to: cmp131.to, budget: { targetPct: 99.9, answered: 1000, allowedBad: 1, bad: 30, remainingPct: -2900 },
  timeline: [],
  byClient: partial ? [] : [{ key: '192.168.2.50', name: client, bad: 28, sharePct: 93.3, exact: false, errorMax: 1 }],
  byName: partial ? [] : [{ key: 'webex.example.com', bad: 20, sharePct: 66.7, exact: false, errorMax: 1 }],
  byStatus: [], byUpstream: [], byRcode: [], byNode: [],
  coverage: partial ? { topListsFromHours: 2, approximate: true, partialNodes: ['b'] } : { topListsFromHours: 7, approximate: true },
});

async function routeCluster131(attribution: URLSearchParams[]) {
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: cmp131.view }));
  await page.route('**/api/v1/cluster/rollout', (route) => route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '0.5.0', stage: 'none', nodes: [] } }));
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  await page.route('**/api/v1/cluster/compare*', (route) => route.fulfill({ json: cmp131.compare }));
  await page.route('**/api/v1/stats/slo/attribution*', (route) => {
    const q = new URL(route.request().url()).searchParams;
    attribution.push(q);
    // The latency objective's lists for node b cover only part of the window.
    return route.fulfill({ json: attribution131('test laptop', q.get('objective') === 'latency') });
  });
}

async function unrouteCluster131() {
  for (const u of ['**/api/v1/cluster', '**/api/v1/cluster/rollout', '**/api/v1/cluster/versions', '**/api/v1/cluster/compare*', '**/api/v1/stats/slo/attribution*']) await page.unroute(u);
}

// REQ: OBS-028 (ADR-219, GitHub issue #131) — the Compare tab still says how many nodes are odd, from
// any tab, but not in warning colours: it is a lens, not a condition.
test('obs_028 compare tab count is not an alert', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await routeCluster131([]);
  await page.goto('/#/cluster');
  // A fresh page: the Cluster page reads the comparison when it opens, then once a minute.
  await page.reload();
  await expect(page.getByTestId('tab-compare')).toContainText('3 odd');
  await expect(page.getByTestId('tab-compare').locator('.count')).toBeVisible();
  await expect(page.getByTestId('tab-compare').locator('.count.alert')).toHaveCount(0);
  await unrouteCluster131();
});

// REQ: OBS-028 (ADR-219, GitHub issue #131) — each finding opens the query log for its node, its
// window (from when it started, else the window's start, to the window's end) and the answers
// behind it; who is behind it is read only when asked, never on the tab's poll.
test('obs_028 a finding opens the query log for its node, window and outcome', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const attribution: URLSearchParams[] = [];
  await routeCluster131(attribution);
  const asked: URLSearchParams[] = [];
  await page.route('**/api/v1/queries?**', (route) => {
    asked.push(new URL(route.request().url()).searchParams);
    return route.fulfill({ json: { items: [], scanned: { segments: 0, blocksRead: 0, blocksTotal: 0, rowsScanned: 0 } } });
  });
  try {
    await page.goto('/#/cluster?tab=compare');
    await page.reload();
    const grid = page.getByTestId('compare-grid');
    await expect(grid).toBeVisible();
    const link = (node: string, metric: string) =>
      grid.locator(`[data-testid="compare-cell"][data-node="${node}"][data-metric="${metric}"]`).getByTestId('compare-log-link');
    const params = async (node: string, metric: string) => new URLSearchParams(((await link(node, metric).getAttribute('href')) ?? '').split('?')[1] ?? '');
    const { from, to, since } = cmp131;
    const want: [string, string, Record<string, string>][] = [
      ['c-pod', 'servfailPct', { scope: 'node:id-c', rcode: 'SERVFAIL', from: since, to }],
      ['b', 'slowPct', { scope: 'node:id-b', minLatencyMs: '200', from, to }],
      ['b', 'fromCachePct', { scope: 'node:id-b', status: 'forwarded', from, to }],
      ['a', 'upstreamFailPct', { scope: 'node:id-a', status: 'servfail,stale', from, to }],
      // 4.6 ms: whole milliseconds rounded down, so no answer slower than 4.6 ms is left out.
      ['c-pod', 'p99Us', { scope: 'node:id-c', minLatencyMs: '4', from, to }],
      ['a', 'p50Us', { scope: 'node:id-a', minLatencyMs: '1', from, to }],
    ];
    for (const [node, metric, w] of want) {
      expect(Object.fromEntries(await params(node, metric)), `${node} ${metric}`).toEqual(w);
    }
    await expect(link('a', 'upstreamFailPct')).toContainText('approximate');
    await expect(link('c-pod', 'servfailPct')).not.toContainText('approximate');
    // The log filters whole milliseconds: a latency under 1 ms says what its link lists.
    await expect(link('a', 'p50Us')).toContainText('1 ms and slower');
    await expect(link('c-pod', 'p99Us')).not.toContainText('1 ms and slower');
    // Who is behind it: nothing read until asked.
    expect(attribution).toHaveLength(0);
    const cell = grid.locator('[data-testid="compare-cell"][data-node="c-pod"][data-metric="servfailPct"]');
    await cell.getByTestId('compare-who').click();
    await expect(cell.getByTestId('compare-who-panel')).toContainText('test laptop');
    await expect(cell.getByTestId('compare-who-panel')).toContainText('webex.example.com');
    expect(attribution).toHaveLength(1);
    expect(Object.fromEntries(attribution[0])).toMatchObject({ objective: 'availability', scope: 'node:id-c', from: since, to });
    // No such list for the cache share (the attribution counts SERVFAIL and slow answers).
    await expect(grid.locator('[data-testid="compare-cell"][data-node="b"][data-metric="fromCachePct"]').getByTestId('compare-who')).toHaveCount(0);
    // A node whose lists cover only part of the window says so, rather than "None recorded.".
    const slow = grid.locator('[data-testid="compare-cell"][data-node="b"][data-metric="slowPct"]');
    await slow.getByTestId('compare-who').click();
    await expect(slow.getByTestId('compare-who-panel')).toContainText('only part of the window');
    await expect(slow.getByTestId('compare-who-panel')).not.toContainText('None recorded.');
    await slow.getByTestId('compare-who').click();
    // A read still out when the window changes never lands in the panel opened after it.
    const held: Route[] = [];
    const holdFirst = (route: Route) => {
      if (held.length === 0) {
        held.push(route);
        return;
      }
      return route.fulfill({ json: attribution131('second window') });
    };
    await page.route('**/api/v1/stats/slo/attribution*', holdFirst);
    const who = cell.getByTestId('compare-who');
    await who.click();
    await expect(cell.getByTestId('compare-who-panel')).toHaveCount(0);
    await who.click();
    await expect.poll(() => held.length).toBe(1);
    await page.getByRole('button', { name: '6 h', exact: true }).click();
    await expect(cell.getByTestId('compare-who-panel')).toHaveCount(0);
    await who.click();
    await expect(cell.getByTestId('compare-who-panel')).toContainText('second window');
    // The held read is still out: the section is busy until its answer has been handled.
    const section = page.getByTestId('compare');
    await expect(section).toHaveAttribute('aria-busy', 'true');
    await held[0].fulfill({ json: attribution131('first window') });
    await expect(section).toHaveAttribute('aria-busy', 'false');
    await expect(cell.getByTestId('compare-who-panel')).toContainText('second window');
    await expect(cell.getByTestId('compare-who-panel')).not.toContainText('first window');
    await page.unroute('**/api/v1/stats/slo/attribution*', holdFirst);
    await page.getByRole('button', { name: '24 h', exact: true }).click();
    // The link opens the query log with all of it.
    await link('c-pod', 'servfailPct').click();
    await expect(page).toHaveURL(/#\/queries\?/);
    await expect.poll(() => asked.at(-1)?.get('scope')).toBe('node:id-c');
    expect(Object.fromEntries(asked.at(-1)!)).toMatchObject({ scope: 'node:id-c', rcode: 'SERVFAIL', from: since, to });
  } finally {
    await page.unroute('**/api/v1/queries?**');
    await unrouteCluster131();
  }
});

// REQ: OBS-028 (ADR-219, GitHub issue #131) — the query log keeps a node scope and an end from a
// link: a node of this cluster only, shown as text that can be removed; a search keeps both.
test('obs_028 the query log keeps a node scope from a link and shows it', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await routeCluster131([]);
  const asked: URLSearchParams[] = [];
  await page.route('**/api/v1/queries?**', (route) => {
    asked.push(new URL(route.request().url()).searchParams);
    return route.fulfill({ json: { items: [], scanned: { segments: 0, blocksRead: 0, blocksTotal: 0, rowsScanned: 0 } } });
  });
  try {
    const { since, to } = cmp131;
    await page.goto(`/#/queries?scope=node%3Aid-c&rcode=SERVFAIL&from=${encodeURIComponent(since)}&to=${encodeURIComponent(to)}`);
    // A fresh page: it reads the cluster's nodes once, when a link first brings a scope.
    await page.reload();
    await expect(page.getByTestId('scope-filter')).toContainText('c-pod');
    await expect.poll(() => asked.at(-1)?.get('scope')).toBe('node:id-c');
    expect(asked.every((q) => q.get('scope') === 'node:id-c'), 'no read without the scope first').toBe(true);
    expect(Object.fromEntries(asked.at(-1)!)).toMatchObject({ rcode: 'SERVFAIL', from: since, to });
    await expect(page.getByTestId('to-filter')).toBeVisible();
    // A search keeps them.
    await page.getByLabel('Name', { exact: true }).fill('webex');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect.poll(() => asked.at(-1)?.get('name')).toBe('webex');
    expect(Object.fromEntries(asked.at(-1)!)).toMatchObject({ scope: 'node:id-c', to });
    // Removed, they are gone from the address and the read.
    await page.getByTestId('scope-remove').click();
    await expect(page.getByTestId('scope-filter')).toHaveCount(0);
    await expect.poll(() => asked.at(-1)?.has('scope')).toBe(false);
    expect(page.url()).not.toContain('scope=');
    await page.getByTestId('to-remove').click();
    await expect.poll(() => asked.at(-1)?.has('to')).toBe(false);
    // A node this cluster doesn't have, or another kind of scope, is not taken, and the page says so.
    await expect(page.getByTestId('scope-not-taken')).toHaveCount(0);
    for (const other of ['node%3Aid-zzz', 'site%3Ahome']) {
      const before = asked.length;
      await page.goto(`/#/queries?scope=${other}&qtype=AAAA`);
      await expect.poll(() => asked.length).toBeGreaterThan(before);
      expect(asked.at(-1)?.get('qtype'), other).toBe('AAAA');
      expect(asked.at(-1)?.has('scope'), other).toBe(false);
      await expect(page.getByTestId('scope-filter')).toHaveCount(0);
      await expect(page.getByTestId('scope-not-taken')).toContainText('every node is shown');
    }
    // A search made before the cluster's nodes are known keeps the link's scope.
    let release = () => {};
    const known = new Promise<void>((r) => (release = r));
    const slowCluster = async (route: Route) => {
      await known;
      await route.fulfill({ json: cmp131.view });
    };
    await page.route('**/api/v1/cluster', slowCluster);
    await page.goto('/#/queries?scope=node%3Aid-b&qtype=MX');
    await page.reload();
    await page.getByLabel('Name', { exact: true }).fill('early');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect(page).toHaveURL(/name=early/);
    expect(page.url()).toContain('scope=node%3Aid-b');
    release();
    await expect.poll(() => asked.at(-1)?.get('name')).toBe('early');
    expect(asked.at(-1)?.get('scope')).toBe('node:id-b');
    await expect(page.getByTestId('scope-filter')).toContainText('b');
    await page.unroute('**/api/v1/cluster', slowCluster);
    // The cluster's nodes can't be read: the scope goes to the server, which checks it, shown as given.
    const failing = (route: Route) => route.fulfill({ status: 503, json: { title: 'unavailable', status: 503 } });
    await page.route('**/api/v1/cluster', failing);
    expectedRefusal = /status of 503/;
    await page.goto('/#/queries?scope=node%3Aid-q');
    await page.reload();
    await expect(page.getByTestId('scope-filter')).toContainText('id-q');
    await expect.poll(() => asked.at(-1)?.get('scope')).toBe('node:id-q');
    await page.unroute('**/api/v1/cluster', failing);
  } finally {
    expectedRefusal = null;
    await page.unroute('**/api/v1/queries?**');
    await unrouteCluster131();
  }
});

// REQ: OBS-031 (ADR-131) — the rhythm strip: a device's drawer shows a time-sync loop as one
// outlined bin with "every 2.5 s", a row opens the query log, a table view, both themes; a
// beacon finding carries its strip.
test('obs_031 rhythm strip', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const bins = (at: number, n: number, smear = false) =>
    Array.from({ length: 24 }, (_, i) => (smear ? (i >= 2 && i <= 12 ? 30 : 0) : i === at ? n : i === at + 1 ? Math.round(n / 50) : 0));
  await page.route('**/api/v1/stats/top?*', (route) => {
    const kind = new URL(route.request().url()).searchParams.get('kind');
    return kind === 'clients' ? route.fulfill({ json: { items: [{ key: '192.168.2.14', count: 1440, groups: ['default'] }] } }) : route.fallback();
  });
  await page.route('**/api/v1/clients/*/rhythm', (route) =>
    route.fulfill({
      json: {
        client: '192.168.2.14', available: true, binsS: [1, 1.5, 2.2, 3.3, 5, 7.5, 11, 17, 25, 38, 56, 84, 126, 190, 285, 427, 640, 960, 1440, 2160, 3240, 4860, 7290],
        domains: [
          { domain: 'ntp.org', hour: bins(3, 1400), recent: bins(3, 2100), dominantBin: 3, dominantSharePct: 98, period: 'every 2.5 s', regularHours: 0, knownPeriodic: true, meanPerHour: 1440 },
          { domain: 'example.com', hour: bins(0, 0, true), recent: bins(0, 0, true), dominantBin: 2, dominantSharePct: 9.1, regularHours: 0, knownPeriodic: false, meanPerHour: 300 },
        ],
      },
    }),
  );
  await page.goto('/#/clients');
  await page.getByTestId('open-rhythm').first().click();
  const strip = page.getByTestId('rhythm');
  await expect(strip.getByTestId('rhythm-row')).toHaveCount(2);
  await expect(strip.getByTestId('rhythm-period')).toHaveText('every 2.5 s');
  await expect(strip.locator('rect.dominant')).toHaveCount(1);
  await expect(strip.locator('rect.dominant')).toHaveAttribute('data-bin', '3');
  await expect(strip).toContainText('usual');
  // This hour and recent switch the arrays.
  await strip.getByRole('button', { name: 'This hour' }).click();
  await expect(strip.locator('rect.dominant')).toHaveAttribute('data-n', '1400');
  // The table: the bins as numbers.
  await strip.getByTestId('rhythm-table-toggle').check();
  await expect(strip.getByTestId('rhythm-table').locator('tbody tr')).toHaveCount(2);
  await expect(strip.getByTestId('rhythm-table').locator('tbody tr').first()).toContainText('1,400');
  await strip.getByTestId('rhythm-table-toggle').uncheck();
  // Both themes draw it.
  for (const theme of ['dark', 'light']) {
    await page.evaluate((t) => (document.documentElement.dataset.theme = t), theme);
    await expect(strip.locator('rect.dominant')).toBeVisible();
  }
  // A row opens that device's queries for the name.
  await strip.getByTestId('rhythm-row').first().click();
  await expect(page).toHaveURL(/#\/queries\?.*client=192\.168\.2\.14.*name=ntp\.org/);
  await page.unroute('**/api/v1/stats/top?*');
  await page.unroute('**/api/v1/clients/*/rhythm');

  // A beacon finding shows its strip inline.
  await page.route('**/api/v1/analytics/anomalies?*', (route) =>
    route.fulfill({
      json: {
        items: [{
          id: '6a2c0e00b1b2c3d4', kind: 'beacon', client: '192.168.1.40', domain: 'c2.example', windowStart: '2026-10-08T10:00:00.000Z',
          windowSeconds: 14400, observed: 300, baseline: 0, spread: 1.2, threshold: 15, detail: 'every 300 s ± 1.2 s for 4 hours; it wasn\'t periodic before',
          rhythm: bins(15, 48),
        }],
      },
    }),
  );
  await page.goto('/#/anomalies');
  await expect(page.getByTestId('anomaly').getByTestId('rhythm').locator('rect.dominant')).toHaveAttribute('data-bin', '15');
  await page.unroute('**/api/v1/analytics/anomalies?*');
  await page.evaluate(() => delete document.documentElement.dataset.theme);
});

// REQ: OBS-034 (ADR-134) — a device's day: the Timeline tab draws the lanes, an event opens its
// page, a lane label opens the query log, the table view, both themes, and the deep link from a
// finding.
test('obs_034 device timeline', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const day = Math.floor(Date.now() / 1000 / 86_400) * 86_400 - 86_400;
  const bins = Array.from({ length: 288 }, (_, i) => day + i * 300);
  const counts = (f: (i: number) => number) => bins.map((_, i) => f(i));
  const zero = counts(() => 0);
  const timeline = {
    client: '192.168.2.14', from: new Date(day * 1000).toISOString(), to: new Date((day + 86_400) * 1000).toISOString(), binSeconds: 300, bins,
    lanes: [
      { domain: 'ntp.org', counts: counts((i) => (i >= 168 && i < 222 ? 120 : 0)), blocked: zero, slow: zero, total: 6480, blockedTotal: 0, firstSeenTime: new Date((day + 168 * 300) * 1000).toISOString() },
      { domain: 'example.com', counts: counts((i) => (i % 12 === 0 ? 10 : 0)), blocked: zero, slow: counts((i) => (i === 2 ? 2 : 0)), total: 240, blockedTotal: 0 },
      { domain: 'ads.example', counts: counts((i) => ([30, 100, 200].includes(i) ? 12 : 0)), blocked: counts((i) => ([30, 100, 200].includes(i) ? 12 : 0)), slow: zero, total: 36, blockedTotal: 36 },
    ],
    queries: counts((i) => (i >= 168 && i < 222 ? 120 : 0) + (i % 12 === 0 ? 10 : 0)),
    p99Ms: counts((i) => (i % 12 === 0 ? 14 : 0)).map((v) => (v ? v : null)),
    events: [
      { time: new Date((day + 168 * 300) * 1000).toISOString(), timeUnixSeconds: day + 168 * 300, kind: 'firstSeen', summary: 'first query to ntp.org', href: '#/queries?client=192.168.2.14&name=ntp.org&match=suffix', domain: 'ntp.org' },
      ...[30, 100, 200].map((i) => ({ time: new Date((day + i * 300) * 1000).toISOString(), timeUnixSeconds: day + i * 300, kind: 'blockedBurst', summary: '12 blocked in 5 min, mostly ads.example', href: '#/queries?client=192.168.2.14&status=blocked', domain: 'ads.example' })),
      // REQ: OBS-034 (T14.12) — the device's identity changed.
      { time: new Date((day + 170 * 300) * 1000).toISOString(), timeUnixSeconds: day + 170 * 300, kind: 'identity', summary: 'now looks like Roku player (was unknown)', href: '#/clients?device=192.168.2.14&view=rhythm' },
    ],
    markers: [{ t: new Date((day + 3600) * 1000).toISOString(), tUnixMs: (day + 3600) * 1000, kind: 'config.applied', summary: 'configuration 312 applied' }],
    source: 'querylog', truncated: false,
  };
  const asked: string[] = [];
  await page.route('**/api/v1/clients/*/timeline*', (route) => {
    asked.push(new URL(route.request().url()).searchParams.get('from') ?? '');
    return route.fulfill({ json: timeline });
  });
  await page.route('**/api/v1/clients/*/rhythm', (route) => route.fulfill({ json: { client: '192.168.2.14', available: true, binsS: [], domains: [] } }));
  await page.goto('/#/clients?device=192.168.2.14&view=timeline');
  const tl = page.getByTestId('timeline');
  const cv = tl.getByTestId('timeline-canvas');
  await expect(cv).toHaveAttribute('data-lanes', '3');
  await expect(cv).toHaveAttribute('data-bins', '288');
  await expect(tl.getByTestId('timeline-lane')).toHaveCount(3);
  await expect(tl.getByTestId('timeline-event')).toHaveCount(5);
  await expect(tl.locator('[data-testid="timeline-event"][data-kind="identity"]')).toHaveClass(/diamond/);
  await expect(tl.locator('[data-testid="timeline-event"][data-kind="blockedBurst"]')).toHaveCount(3);
  await expect(tl.getByTestId('timeline-marker')).toHaveCount(1);
  await expect(tl.getByTestId('timeline-new')).toHaveCount(1);
  // Drawn, in both themes.
  const inked = () =>
    cv.evaluate((c: HTMLCanvasElement) => {
      const d = c.getContext('2d')!.getImageData(0, 0, c.width, c.height).data;
      let n = 0;
      for (let i = 3; i < d.length; i += 4) if (d[i] > 0) n++;
      return n;
    });
  for (const theme of ['dark', 'light']) {
    await page.evaluate((t) => (document.documentElement.dataset.theme = t), theme);
    await expect.poll(inked).toBeGreaterThan(500);
  }
  await page.evaluate(() => delete document.documentElement.dataset.theme);
  // Hover a cell in ntp.org's lane.
  const box = (await cv.boundingBox())!;
  await page.mouse.move(box.x + (180.5 / 288) * box.width, box.y + 9);
  await expect(tl.getByTestId('timeline-tip')).toContainText('ntp.org · 120 queries, 0 blocked');
  // The window is asked for.
  await tl.getByRole('button', { name: '7 d', exact: true }).click();
  await expect.poll(() => asked.at(-1)).toBe('-7d');
  // The table.
  await tl.getByTestId('timeline-table-toggle').check();
  await expect(tl.getByTestId('timeline-table').locator('tbody tr')).toHaveCount(4);
  await tl.getByTestId('timeline-table-toggle').uncheck();
  // A lane label opens the query log for the device and the name.
  await tl.getByTestId('timeline-lane').first().click();
  await expect(page).toHaveURL(/#\/queries\?.*client=192\.168\.2\.14.*name=ntp\.org/);
  // An event opens its page.
  await page.goto('/#/clients?device=192.168.2.14&view=timeline');
  await tl.locator('[data-testid="timeline-event"][data-kind="blockedBurst"]').first().click();
  await expect(page).toHaveURL(/#\/queries\?client=192\.168\.2\.14&status=blocked/);
  // A finding links to the device's day.
  await page.route('**/api/v1/analytics/anomalies?*', (route) =>
    route.fulfill({ json: { items: [{ id: '6a2c0e00c1b2c3d4', kind: 'rate_spike', client: '192.168.2.14', windowStart: new Date(day * 1000).toISOString(), windowSeconds: 3600, observed: 4000, baseline: 100, spread: 20, threshold: 300, detail: '4000 queries in an hour' }] } }),
  );
  await page.goto('/#/anomalies');
  await page.getByTestId('see-the-day').click();
  await expect(page).toHaveURL(/#\/clients\?device=192\.168\.2\.14&view=timeline/);
  await expect(page.getByTestId('timeline-canvas')).toBeVisible();
  await page.unroute('**/api/v1/analytics/anomalies?*');
  await page.unroute('**/api/v1/clients/*/timeline*');
  await page.unroute('**/api/v1/clients/*/rhythm');
});

// REQ: OBS-035 (ADR-135) — the wall's moving parts, checked directly: tweens land exactly on
// both layouts, the flow never carries more than 60 particles, the ticker keeps the newest 50,
// and the animation loop stops while the tab is hidden.
test('obs_035 wall helpers', async () => {
  expect(parsePanels('slo,flow,nope,slo')).toEqual(['slo', 'flow']);
  expect(parsePanels(null)).toEqual(['map', 'flow', 'slo', 'latency', 'heat', 'kpi']);
  expect([parseEvery('5'), parseEvery('1'), parseEvery(null), parseEvery('9999')]).toEqual([5, 5, 20, 600]);
  expect([motionAllowed(null, false), motionAllowed('off', false), motionAllowed(null, true)]).toEqual([true, false, false]);
  const a = new Map<string, Box>([['x', { x: 0, y: 0, w: 10, h: 10 }], ['y', { x: 10, y: 0, w: 5, h: 10 }]]);
  const b = new Map<string, Box>([['x', { x: 2, y: 3, w: 8, h: 7 }], ['z', { x: 20, y: 20, w: 4, h: 4 }]]);
  expect(lerpBoxes(a, b, 1)).toEqual(b);
  const t0 = lerpBoxes(a, b, 0);
  expect(t0.get('x')).toEqual(a.get('x'));
  expect(t0.get('z')).toEqual({ x: 22, y: 22, w: 0, h: 0 });
  expect(t0.has('y')).toBe(false);
  const counts = Array.from({ length: 200 }, (_, i) => 1 + (i % 7) * 100);
  expect(dotBudget(counts).reduce((x, y) => x + y, 0)).toBeLessThanOrEqual(60);
  const p = new Particles();
  p.plan(counts);
  for (let i = 0; i < 100; i++) p.step(0.016);
  expect(p.dots.length).toBeLessThanOrEqual(60);
  expect(p.dots.every((d) => d.t >= 0 && d.t < 1)).toBe(true);
  const ticker = new Ticker<number>(50);
  for (let s = 0; s < 10; s++) ticker.push(Array.from({ length: 1000 }, (_, i) => s * 1000 + i));
  expect(ticker.items.length).toBe(50);
  expect(ticker.items[0]).toBe(9999);
  expect(ticker.items[49]).toBe(9950);
  // The loop: hidden stops it within the frame, visible resumes it.
  let hidden = false;
  let frames = 0;
  const queue = new Map<number, (t: number) => void>();
  let next = 1;
  const loop = new Loop(() => frames++, {
    request: (cb) => (queue.set(next, cb), next++),
    cancel: (id) => void queue.delete(id),
    hidden: () => hidden,
  });
  const run = (t: number) => {
    const cbs = [...queue.entries()];
    queue.clear();
    for (const [, cb] of cbs) cb(t);
  };
  loop.start();
  run(16);
  run(32);
  expect(frames).toBe(2);
  hidden = true;
  loop.visibility();
  expect(loop.running).toBe(false);
  run(48);
  expect(frames).toBe(2);
  hidden = false;
  loop.visibility();
  run(64);
  expect(frames).toBe(3);
  loop.stop();
  expect(loop.running).toBe(false);

  // REQ: OBS-035 (T14.15) — layouts for the screen: the class, then slots that each fit their
  // panel, never overlap, stay inside the area, and fill most of it; a large screen shows all six
  // at once; a phone rotates one.
  expect([screenClass(390, 844), screenClass(1080, 1920), screenClass(1920, 1080), screenClass(2560, 1080), screenClass(2560, 1440)]).toEqual(
    ['compact', 'portrait', 'standard', 'ultrawide', 'large'],
  );
  expect(screenClass(2250, 1100)).toBe('standard');
  expect(screenClassStable(2250, 1100, 'ultrawide')).toBe('ultrawide'); // just under 2.1 × as wide: kept
  expect(screenClassStable(1800, 1100, 'ultrawide')).toBe('standard');
  expect(parseLayout('grid')).toBe('grid');
  expect(parseLayout('nope')).toBe('auto');
  const all = parsePanels(null);
  for (const [w, h, slots] of [[390, 760, 1], [1080, 1700, 2], [1840, 900, 3], [2480, 900, 5], [1950, 1300, 3], [3800, 2000, 6]] as const) {
    const l = chooseLayout(w, h, all);
    expect(l.slots.length, `${w}x${h}`).toBe(slots);
    let area = 0;
    l.slots.forEach((a, i) => {
      area += a.w * a.h;
      expect(a.x >= 0 && a.y >= 0 && a.x + a.w <= w + 0.5 && a.y + a.h <= h + 0.5).toBe(true);
      for (const p of a.panels) if (l.slots.length > 1 && a.panels.length === 1) expect(a.w >= PANEL_MIN[p].w && a.h >= PANEL_MIN[p].h).toBe(true);
      l.slots.slice(i + 1).forEach((b) => {
        const overlap = Math.max(0, Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x)) * Math.max(0, Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y));
        expect(overlap, `${w}x${h} slots ${i}`).toBeLessThan(1);
      });
    });
    expect(area / (w * h), `${w}x${h} fill`).toBeGreaterThan(0.99);
    // Every panel is somewhere.
    expect(new Set(l.slots.flatMap((x) => x.panels)).size).toBe(all.length);
  }
  const large = chooseLayout(2000, 1300, all, 'large');
  expect(large.slots.length).toBe(6);
  expect(large.slots.every((x) => x.panels.length === 1)).toBe(true);
  expect(large.tailSide).toBe(true);
  // A TV: the map leads, the small panels take the side.
  const tv = chooseLayout(1840, 900, all);
  expect(tv.slots[0].panels[0]).toBe('map');
  expect(tv.slots.slice(1).map((x) => x.panels[0]).sort()).toEqual(['kpi', 'slo']);
  // Portrait: the big lower slot takes a big panel, not a small one.
  expect(chooseLayout(1080, 1700, all).slots[1].panels[0]).toBe('flow');
  expect(chooseLayout(1840, 900, all, 'single').slots.length).toBe(1);
  // One loop for every panel.
  const q2 = new Map<number, (t: number) => void>();
  let n2 = 1;
  const hub = new FrameHub({ request: (cb) => (q2.set(n2, cb), n2++), cancel: (id) => void q2.delete(id), hidden: () => false });
  let ca = 0;
  let cb = 0;
  const offA = hub.add(() => ca++);
  const offB = hub.add(() => cb++);
  const run2 = (t: number) => {
    const fns = [...q2.values()];
    q2.clear();
    for (const fn of fns) fn(t);
  };
  run2(16);
  expect([ca, cb, q2.size]).toEqual([1, 1, 1]);
  offA();
  run2(32);
  expect([ca, cb]).toEqual([1, 2]);
  offB();
  expect(hub.running).toBe(false);
});

// REQ: OBS-035 (ADR-135) — the wall display: no navigation, the panels the URL names in its
// order, rotation on the timer, every panel renders, Space pauses, motion=off animates nothing,
// Esc goes back to the dashboard.
test('obs_035 wall', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  // `layout=single`: at this size the default layout shows both panels at once and nothing rotates.
  // The one slot lists the big panel first and the small one (`slo`) after it, so `flow` shows
  // first and `slo` takes over after 5 s (the dots below keep the address's order).
  await page.goto('/#/wall?layout=single&panels=slo,flow&every=5');
  const wall = page.getByTestId('wall');
  await expect(wall).toBeVisible();
  await expect(page.locator('nav.side')).toHaveCount(0);
  await expect(page.locator('header.top')).toHaveCount(0);
  await expect(page.getByTestId('wall-order').locator('li')).toHaveCount(2);
  expect(await page.getByTestId('wall-order').locator('li').evaluateAll((els) => els.map((e) => (e as HTMLElement).dataset.panel))).toEqual(['slo', 'flow']);
  await expect(page.getByTestId('wall-panel-flow')).toBeVisible();
  await expect(page.getByTestId('wall-tail')).toBeVisible();
  // Rotates after 5 s.
  await expect(page.getByTestId('wall-panel-slo')).toBeVisible({ timeout: 9000 });
  // Every panel renders.
  // One at a time (`layout=single`): every panel renders in turn.
  await page.goto('/#/wall?layout=single');
  for (const id of ['map', 'flow', 'slo', 'latency', 'heat', 'kpi']) {
    await expect(page.getByTestId(`wall-panel-${id}`)).toBeVisible();
    await expect(page.getByTestId(`wall-${id}`)).toBeAttached();
    await page.keyboard.press('ArrowRight');
  }
  await expect(page.getByTestId('wall-panel-map')).toBeVisible();
  // The latency heatmap's controls are hidden on the wall.
  for (let i = 0; i < 3; i++) await page.keyboard.press('ArrowLeft');
  await expect(page.getByTestId('wall-latency').locator('.controls')).toHaveCount(0);
  // Space pauses.
  await page.keyboard.press(' ');
  await expect(page.getByTestId('wall-paused')).toBeVisible();
  await expect(page.getByTestId('wall-progress')).toHaveCount(0);
  // No motion: no animation classes.
  await page.goto('/#/wall?motion=off&panels=map,flow');
  await expect(wall).toHaveAttribute('data-motion', 'off');
  await expect(wall).not.toHaveClass(/motion/);
  await expect(page.locator('.progress.run, .pulse')).toHaveCount(0);
  await expect(page.getByTestId('wall-flow').locator('circle.dot')).toHaveCount(0);
  // Esc: back to the dashboard.
  await page.keyboard.press('Escape');
  await expect(page).toHaveURL(/#\/$/);
  await expect(page.locator('nav.side')).toBeVisible();
});

// REQ: OBS-035 (#69) — a panel the viewer moved to stays put when the wall's area is measured
// again. A resize rebuilds the layout object, and that must not send the slot back to its first
// panel (only a different address, or a different set of panels per slot, does).
test('obs_035 wall keeps its place when remeasured', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/wall?layout=single&every=600');
  const slot = page.getByTestId('wall-slot');
  await expect(slot).toHaveAttribute('data-panel', 'map');
  await page.keyboard.press('ArrowRight');
  await expect(slot).toHaveAttribute('data-panel', 'flow');
  // Each resize changes the panel area's size, so the layout is computed again; two frames let
  // the browser's resize notification reach the page (it comes after the first frame's callbacks).
  for (const [width, height] of [[1100, 700], [1280, 800], [1200, 760]]) {
    await page.setViewportSize({ width, height });
    await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    await expect(slot).toHaveAttribute('data-panel', 'flow');
  }
  await page.keyboard.press('ArrowRight');
  await expect(slot).toHaveAttribute('data-panel', 'slo');
  // The shared page goes back as the next test expects it.
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
});

// REQ: OBS-035 (#69) — the order CI hit: the address changes to `layout=single` and the viewer
// presses a key before the page has measured its panel area again (the one-panel title that
// appears shrinks it). One task does the address change and the key press, so no frame, and so
// no resize notification, can come between them; the measure always lands after the key.
test('obs_035 wall keeps its panel when the area is measured after a key press', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/wall?panels=slo,flow&every=600');
  const slot = page.getByTestId('wall-slot');
  const area = page.getByTestId('wall-area');
  await expect(slot).toHaveCount(2);
  const frames = (n: number) =>
    page.evaluate(
      (n) =>
        new Promise<void>((done) => {
          const next = (left: number) => (left === 0 ? done() : requestAnimationFrame(() => next(left - 1)));
          next(n);
        }),
      n,
    );
  await frames(2); // measured and settled with both panels showing
  const before = await area.evaluate((e) => e.clientHeight);
  const seen = await page.evaluate(async () => {
    const panel = () => document.querySelector('[data-testid="wall-slot"]')?.getAttribute('data-panel') ?? '';
    const slots = () => document.querySelectorAll('[data-testid="wall-slot"]').length;
    // Svelte updates in a microtask: wait for it by yielding microtasks only (never a frame).
    const until = async (done: () => boolean) => {
      for (let i = 0; i < 1000 && !done(); i++) await Promise.resolve();
      return done();
    };
    history.replaceState(null, '', '#/wall?layout=single&every=600');
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const single = await until(() => slots() === 1 && panel() === 'map' && !!document.querySelector('h1.title'));
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight' }));
    const moved = await until(() => panel() === 'flow');
    return { single, moved };
  });
  expect(seen, 'the one-panel wall, then flow, before any frame').toEqual({ single: true, moved: true });
  await frames(2); // the resize notification for the shorter area arrives here
  expect(await area.evaluate((e) => e.clientHeight), 'the title made the area shorter').toBeLessThan(before);
  await expect(slot).toHaveAttribute('data-panel', 'flow');
  // The shared page goes back as the next test expects it.
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
});

// REQ: OBS-036 — a chatty loop is shown with its strip and marked informational, and the
// sidebar badge doesn't count it.
test('obs_036 chatty loop', async () => {
  const strip = Array.from({ length: 24 }, (_, i) => (i === 3 ? 1400 : i === 4 ? 20 : 0));
  const f = (id: string, kind: string, informational: boolean) => ({
    id, kind, client: '192.168.2.14', domain: 'ntp.org', windowStart: '2026-10-17T03:00:00.000Z', windowSeconds: 3600,
    observed: 1440, baseline: 2.5, spread: 98, threshold: 120, detail: 'asked every 2.5 s: 1440 queries this hour (informational)',
    rhythm: strip, ...(informational ? { informational: true } : {}),
  });
  let items = [f('6a2c0e00d1b2c3d4', 'chatty_loop', true)];
  await page.route('**/api/v1/analytics/anomalies?*', (route) => route.fulfill({ json: { items } }));
  await page.goto('/#/anomalies');
  await page.reload(); // the sidebar badge loads at start
  const card = page.getByTestId('anomaly');
  await expect(card).toContainText('Chatty loop');
  await expect(card.getByTestId('informational')).toBeVisible();
  await expect(card.getByTestId('rhythm').locator('rect.dominant')).toHaveAttribute('data-bin', '3');
  await expect(page.locator('a.nav[href="#/anomalies"] .count')).toHaveCount(0);
  // A real anomaly beside it is counted.
  items = [...items, f('6a2c0e00e1b2c3d4', 'beacon', false)];
  await page.reload();
  await expect(page.locator('a.nav[href="#/anomalies"] .count')).toHaveText('1');
  await page.unroute('**/api/v1/analytics/anomalies?*');
});

// REQ: OBS-035 — the Wall button sits in the header between pause and theme, styled like them
// (Advanced view), and opens the wall.
test('obs_035 wall button in the header', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  const wall = page.getByTestId('open-wall');
  await expect(wall).toHaveClass(/icon-btn/);
  const order = await page.locator('header.top .icon-btn').evaluateAll((els) => els.map((e) => e.getAttribute('aria-label') ?? ''));
  const i = order.indexOf('Wall display');
  expect(order[i - 1]).toBe('Pause blocking');
  expect(order[i + 1]).toMatch(/^Theme:/);
  const [w, t] = [await wall.boundingBox(), await page.getByRole('button', { name: /^Theme:/ }).boundingBox()];
  expect(Math.abs(w!.y - t!.y)).toBeLessThan(2);
  expect(Math.abs(w!.height - t!.height)).toBeLessThan(2);
  await wall.click();
  await expect(page.getByTestId('wall')).toBeVisible();
  await page.keyboard.press('Escape');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await expect(page.getByTestId('open-wall')).toHaveCount(0);
});

// REQ: OBS-035 (T14.13, ADR-140) — a wall display: an admin makes a link, a fresh browser opens
// it and sees only the wall (other pages and changes refused), and revoking it signs the
// screen out.
test('obs_035 wall display link', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/settings?tab=users');
  const card = page.getByTestId('wall-displays');
  await card.getByTestId('display-name').fill('hallway');
  await card.getByTestId('display-create').click();
  const shown = card.getByTestId('display-link');
  await expect(shown).toContainText('#/display?code=tt_');
  const link = (await shown.locator('.link').textContent())!.trim();
  await expect(card.getByTestId('display-row')).toHaveCount(1);
  // The API never lists it among the user's tokens.
  const tokens = await (await page.request.get('/api/v1/tokens')).json();
  expect(tokens.items.some((t: { name: string }) => t.name === 'hallway')).toBe(false);

  const ctx = await page.context().browser()!.newContext();
  const wall = await ctx.newPage();
  await wall.goto(link + '&panels=slo');
  await expect(wall.getByTestId('wall')).toBeVisible();
  await expect(wall.getByTestId('wall-panel-slo')).toBeVisible();
  expect(wall.url()).not.toContain('code=');
  // Only the wall: another page still shows the wall, Esc stays.
  await wall.goto(new URL('/#/settings', wall.url()).toString());
  await expect(wall.getByTestId('wall')).toBeVisible();
  await wall.keyboard.press('Escape');
  await expect(wall.getByTestId('wall')).toBeVisible();
  // Its session reads the wall's data and nothing else.
  expect((await wall.request.get('/api/v1/stats/slo')).status()).toBe(200);
  expect((await wall.request.get('/api/v1/clients')).status()).toBe(403);
  expect((await wall.request.get('/api/v1/tokens')).status()).toBe(403);
  const me = await (await wall.request.get('/api/v1/auth/me')).json();
  expect(me.display).toBe('hallway');
  // The code is no API token.
  const code = new URL(link.replace('#/display', '/display')).searchParams.get('code')!;
  expect((await wall.request.get('/api/v1/stats/slo', { headers: { authorization: `Bearer ${code}` } })).status()).toBe(401);

  // Revoked: the screen is signed out.
  await card.getByTestId('display-revoke').click();
  await expect(card.getByTestId('display-row')).toHaveCount(0);
  expect((await wall.request.get('/api/v1/stats/slo')).status()).toBe(401);
  await wall.reload();
  await expect(wall.getByTestId('wall')).toHaveCount(0);
  await ctx.close();
});

// REQ: OBS-035 (T14.15, ADR-141) — the wall fits the screen: one panel on a phone, two stacked on
// a portrait screen, a hero and two side panels on a TV, five on an ultrawide, all six at once on
// a large screen (the tail beside them), never a scrollbar.
test('obs_035 wall layouts', async () => {
  for (const [w, h, cls, slots] of [
    [390, 844, 'compact', 1],
    [1080, 1700, 'portrait', 2],
    [1920, 1080, 'standard', 3],
    [2560, 1080, 'ultrawide', 5],
    [2600, 1440, 'large', 6],
  ] as const) {
    await page.setViewportSize({ width: w, height: h });
    await page.goto('/#/wall?motion=off');
    const wall = page.getByTestId('wall');
    await expect(wall).toHaveAttribute('data-class', cls);
    await expect(wall).toHaveAttribute('data-slots', String(slots));
    await expect(page.getByTestId('wall-slot')).toHaveCount(slots);
    const fits = await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1 && document.documentElement.scrollHeight <= innerHeight + 1);
    expect(fits, `${w}x${h} scrolls`).toBe(true);
    if (cls === 'large') {
      await expect(page.locator('[data-testid="wall-slot"][data-rotates="yes"]')).toHaveCount(0);
      await expect(page.getByTestId('wall-tail')).toHaveAttribute('data-side', 'yes');
      await expect(page.getByTestId('wall-kpi')).toBeVisible();
    }
    if (cls === 'standard') {
      const side = await page.locator('[data-testid="wall-slot"]').evaluateAll((els) => els.slice(1).map((e) => (e as HTMLElement).dataset.panel).sort());
      expect(side).toEqual(['kpi', 'slo']);
    }
  }
  // Forced: `layout=single` on a big screen shows one panel.
  await page.goto('/#/wall?layout=single&motion=off');
  await expect(page.getByTestId('wall')).toHaveAttribute('data-slots', '1');
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
});

// REQ: CLU-002 — the sidebar's footer says which kind of node this UI belongs to, in a cluster
// only (stubbed: the e2e server runs alone).
test('clu_002 the footer names the node and its role', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  await expect(page.getByTestId('build-footer')).toBeVisible();
  await expect(page.getByTestId('node-role')).toHaveCount(0);
  const cluster = (primary: boolean) => ({
    clusterId: 'c1', name: 'home', nodeId: 'id-a', site: primary ? 'k8s' : 'home-pi', primary,
    certExpiresAt: '2027-01-01T00:00:00Z', configSeq: 9, configCreatedAt: null, configAppliedAt: null,
    lastSyncFetched: 0, lastSyncMs: 0, syncError: null, peers: [],
  });
  for (const primary of [false, true]) {
    await page.route('**/api/v1/system/info', async (route) => {
      const res = await route.fetch();
      const info = await res.json();
      await route.fulfill({ response: res, json: { ...info, cluster: cluster(primary) } });
    });
    await page.reload();
    const role = page.getByTestId('node-role');
    await expect(role).toHaveText(primary ? 'primary' : 'replica');
    await expect(role).toHaveAttribute('title', primary ? /the primary of cluster home/ : /sent to the primary/);
    await page.unroute('**/api/v1/system/info');
  }
  await page.reload();
});

// REQ: FLT-017 (T15.1, AC 7) — Kubernetes workloads as devices, from the server's fixture (no
// API server): the Workloads tab with each group's origin, the chip's glyph and pod, and "Add
// to group…" writing a rule (dry run first) that the workload's next query follows.
test('flt_017 workloads', async () => {
  test.setTimeout(90_000);
  await page.setViewportSize({ width: 1280, height: 800 });
  for (const ip of ['127.0.0.81', '127.0.0.82', '127.0.0.83']) await query('nas.e2e.test', 1, 15354, ip);
  await page.goto('/#/clients?tab=workloads');
  const rows = page.getByTestId('workload-row');
  await expect(rows).toHaveCount(3);
  const jellyfin = rows.filter({ hasText: 'media/deploy/jellyfin' });
  await expect(jellyfin.getByTestId('group-from')).toHaveText('network group');
  await expect(rows.filter({ hasText: 'db/sts/postgres' }).getByTestId('group-from')).toHaveText('pod label');
  await expect(rows.filter({ hasText: 'kube-system/ds/cilium' }).getByTestId('group-from')).toHaveText('namespace label');
  await expect(jellyfin.locator('td').first()).toHaveAttribute('title', 'Deployment');
  // Filter by namespace.
  await page.getByTestId('workload-namespace').selectOption('db');
  await expect(rows).toHaveCount(1);
  await page.getByTestId('workload-namespace').selectOption('');
  // In the query log: the pod's address, named by its workload, with the glyph and the pod.
  await page.goto('/#/queries?client=127.0.0.81');
  const chip = page.getByTestId('workload-chip').first();
  await expect(chip).toContainText('media/deploy/jellyfin');
  await expect(chip.getByLabel('Kubernetes workload')).toBeVisible();
  await expect(chip).toHaveAttribute('title', /pod jellyfin-6c9f7b-abcde/);
  // Kubernetes names it; "Add to group…" previews, then writes a rule.
  await chip.click();
  await expect(page.getByRole('menuitem', { name: /Name this device/ })).toBeDisabled();
  await page.getByRole('menuitem', { name: 'Add to group…' }).click();
  const form = page.getByTestId('workload-group-form');
  await form.getByLabel('Group').selectOption('ipv6only');
  await expect(form.getByRole('button', { name: 'Save' })).toHaveCount(0);
  await form.getByRole('button', { name: 'Preview' }).click();
  await expect(form.getByTestId('workload-dry-run')).toContainText('next query');
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form.getByRole('status')).toContainText('Saved');
  await page.keyboard.press('Escape');
  // A query from any of its pods is then in that group (each try asks again: the table is
  // rebuilt right after the reload, a few milliseconds after the API answers).
  await expect
    .poll(
      async () => {
        await query('flt017.nas.e2e.test', 1, 15354, '127.0.0.82').catch(() => -1);
        const r = await page.request.get('/api/v1/queries?name=flt017.nas.e2e.test&match=exact&limit=1');
        const row = (await r.json()).items?.[0];
        return row ? `${row.group} ${row.clientName}` : '';
      },
      { timeout: 20_000 },
    )
    .toBe('ipv6only media/deploy/jellyfin');
  await page.goto('/#/clients?tab=workloads');
  await expect(page.getByTestId('workload-row').filter({ hasText: 'media/deploy/jellyfin' }).getByTestId('group-from')).toHaveText('rule');
  // The Groups page lists it under its new group.
  await page.goto('/#/groups');
  await expect(page.getByTestId('group-card').filter({ hasText: 'ipv6only' }).getByTestId('group-workloads')).toContainText(
    'media/deploy/jellyfin',
  );
  // Explain says so.
  const e = await (await page.request.get('/api/v1/explain?name=example.org&client=media/deploy/jellyfin')).json();
  expect(e.client.identifiedBy).toBe('kubernetes');
  expect(e.client.workload).toMatchObject({ name: 'media/deploy/jellyfin', groupFrom: 'map' });
});
// REQ: CLU-014 (T15.2, AC 8) — failover drills from the Cluster page (a stubbed two-node
// cluster): Drill… on the replica, the preview with every check and what it does to devices,
// Start, the live counters on the Drills tab, the report (verdicts, time to failover, came back),
// and the drill marker on the dashboard; the real single node refuses a drill (no other node);
// the affinity column in the Advanced view with its help.
test('clu_014 drill', async () => {
  test.setTimeout(90_000);
  await page.setViewportSize({ width: 1280, height: 800 });
  const r = page.request;
  const csrf = (await (await r.get('/api/v1/auth/status')).json()).csrfToken as string;
  // The real node runs alone: a dry run says so, a start is refused.
  const dry = await r.post('/api/v1/nodes/local/drill?dryRun=true', {
    headers: { 'x-csrf-token': csrf },
    data: { forSecs: 30, targets: 'all', reason: 'e2e' },
  });
  expect(dry.status()).toBe(200);
  expect((await dry.json()).checks.find((c: { name: string }) => c.name === 'other_node').ok).toBe(false);
  const refused = await r.post('/api/v1/nodes/local/drill', { headers: { 'x-csrf-token': csrf }, data: { forSecs: 30, targets: 'all', reason: 'e2e' } });
  expect(refused.status()).toBe(409);
  expect((await refused.json()).code).toBe('drill_refused');

  const member = (nodeId: string, site: string, o: Record<string, unknown> = {}) => ({
    nodeId, site, ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.6.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, ...o,
  });
  let drilling = false;
  const view = () => ({
    enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-a', newestConfigSeq: 9, healthy: true, checks: [],
    events: [], conflicts: [], authority: 'primary',
    nodes: [
      member('id-a', 'k8s', { role: 'primary', thisNode: true, link: 'self', rttMs: null }),
      member(
        'id-b',
        'pi',
        drilling
          ? { ready: false, maintenance: { until: new Date(Date.now() + 15_000).toISOString(), since: new Date().toISOString(), reason: 'failover drill: e2e', by: 'admin', secondsLeft: 15 } }
          : {},
      ),
    ],
  });
  const since = new Date(Date.now() - 60_000).toISOString();
  const done = (status: string) => status === 'complete';
  const summary = (status: string) => ({
    id: 'd1-e2e', node: 'pi', since, until: new Date(Date.now() - 45_000).toISOString(), targets: 'group home', reason: 'e2e',
    by: 'admin', status, followed: done(status) ? 1 : 0, stuck: done(status) ? 1 : 0, quiet: 0, elsewhere: 0,
    coveragePercent: done(status) ? 50 : undefined, medianFailoverMs: done(status) ? 1100 : undefined,
    p90FailoverMs: done(status) ? 1100 : undefined, viaBalancer: false, missingNodes: [],
  });
  let state = 'none';
  const checks = [
    { name: 'other_node', ok: true, detail: 'k8s can answer meanwhile.' },
    { name: 'maintenance', ok: true, detail: 'Not in maintenance.' },
    { name: 'recent_drill', ok: true, detail: 'No drill in the last 10 minutes.' },
    { name: 'rollout', ok: true, detail: 'No rollout is baking and the cluster is not pinned.' },
    { name: 'health', ok: true, detail: 'Health is healthy.' },
  ];
  await page.route('**/api/v1/cluster', (route) => route.fulfill({ json: view() }));
  await page.route('**/api/v1/cluster/rollout', (route) =>
    route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '0.6.0', stage: 'none', nodes: [] } }),
  );
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  await page.route('**/api/v1/nodes/id-b/drill**', (route) => {
    const dryRun = route.request().url().includes('dryRun=true');
    if (!dryRun) {
      drilling = true;
      state = 'running';
    }
    return route.fulfill({
      status: dryRun ? 200 : 201,
      json: {
        id: dryRun ? '' : 'd1-e2e', node: 'pi', dryRun, since, until: new Date(Date.now() + 15_000).toISOString(), targets: 'group home',
        targetsResolved: 2, baseline: 5, handover: 'not_needed', checks,
        preview: 'For 15 seconds this node will not answer 2 devices. Devices with a second DNS server switch to it within a few seconds; devices without one lose DNS until the drill ends.',
        devices: dryRun ? [{ client: '192.168.1.20', name: 'laptop' }, { client: '192.168.1.30', name: 'tv' }] : [],
      },
    });
  });
  await page.route('**/api/v1/nodes/pi/drill', (route) =>
    route.fulfill({
      json: { id: 'd1-e2e', node: 'pi', since, until: new Date(Date.now() + 9000).toISOString(), secondsLeft: 9, targets: 'group home', reason: 'e2e', by: 'admin', dropped: 7, devicesDropped: 2 },
    }),
  );
  await page.route('**/api/v1/drills?**', (route) => route.fulfill({ json: { items: state === 'none' ? [] : [summary(state)], missingNodes: [] } }));
  await page.route('**/api/v1/drills/d1-e2e', (route) =>
    route.fulfill({
      json: {
        ...summary('complete'), baseline: 5, overflow: 0, returnedChecked: true,
        nodes: [{ node: 'pi', queries: 40, devices: 4 }, { node: 'k8s', queries: 25, devices: 3 }],
        devices: [
          { client: '192.168.1.30', name: 'tv', group: 'home', verdict: 'stuck', dropped: 12, queriesElsewhere: 0, nodes: [] },
          { client: '192.168.1.20', name: 'laptop', group: 'home', verdict: 'followed', dropped: 3, queriesElsewhere: 9, timeToFailoverMs: 1100, returned: true, nodes: ['k8s'] },
        ],
      },
    }),
  );
  await page.goto('/#/cluster');
  const row = page.getByTestId('cluster-node').filter({ hasText: 'pi' });
  await row.getByTestId('drill-open-form').click();
  const form = page.getByTestId('drill-form');
  await form.getByRole('radio', { name: '15 s' }).check();
  await form.getByRole('radio', { name: 'a group' }).check();
  await form.getByTestId('drill-group').selectOption({ index: 1 });
  await form.getByTestId('drill-reason').fill('e2e');
  await expect(form.getByTestId('drill-start')).toHaveCount(0);
  await form.getByTestId('drill-preview-button').click();
  const preview = form.getByTestId('drill-preview');
  await expect(preview).toContainText('will not answer 2 devices');
  await expect(preview).toContainText('k8s can answer meanwhile');
  await expect(preview).toContainText('laptop, tv');
  await form.getByTestId('drill-start').click();
  await expect(page.getByTestId('drill-note')).toContainText('The report follows');
  // The Drills tab: the running drill, live.
  await page.getByTestId('tab-drills').click();
  await expect(page.getByTestId('drill-counters')).toContainText('7 queries unanswered from 2 devices');
  // Done: the report.
  state = 'complete';
  drilling = false;
  await expect(page.getByTestId('drill-row').first()).toContainText('50', { timeout: 20_000 });
  await page.getByTestId('drill-open').first().click();
  const report = page.getByTestId('drill-report');
  await expect(report.getByTestId('drill-device')).toHaveCount(2);
  await expect(report.getByTestId('drill-device').first()).toContainText('stuck');
  await expect(report.getByTestId('drill-device').nth(1)).toContainText('1.1 s');
  await expect(report.getByTestId('drill-device').nth(1)).toContainText('came back');
  await page.keyboard.press('Escape');
  for (const p of [
    '**/api/v1/cluster',
    '**/api/v1/cluster/rollout',
    '**/api/v1/cluster/versions',
    '**/api/v1/nodes/id-b/drill**',
    '**/api/v1/nodes/pi/drill',
    '**/api/v1/drills?**',
    '**/api/v1/drills/d1-e2e',
  ]) {
    await page.unroute(p);
  }
  // The marker a drill leaves on the dashboard (a stubbed one: this node can't drill).
  const t = new Date(Date.now() - 120_000);
  await page.route('**/api/v1/annotations?**', (route) =>
    route.fulfill({
      json: {
        items: [{ t: t.toISOString(), tUnixMs: t.getTime(), kind: 'drill.ended', summary: 'failover drill on pi: 1 followed, 1 stuck, 0 quiet (50 % coverage)' }],
        truncated: false,
        missingNodes: [],
      },
    }),
  );
  // A reload: the markers are fetched at most once a minute, and the app kept the real ones.
  await page.goto('/#/');
  await page.reload();
  const chart = page.getByTestId('dashboard-chart');
  await expect(chart.getByTestId('chart-markers').getByRole('button', { name: /failover drill on pi/ })).toBeVisible({ timeout: 20_000 });
  await page.unroute('**/api/v1/annotations?**');
  // The affinity column: Advanced view, with its caveat in the help (stubbed: two nodes).
  await page.route('**/api/v1/clients/affinity**', (route) =>
    route.fulfill({
      json: {
        windowDays: 7, missingNodes: [], caveat: 'Run a drill to find out.',
        items: [{ client: '127.0.0.1', queries: 10, nodes: [{ node: 'pi', queries: 10 }, { node: 'k8s', queries: 0 }], topNode: 'pi', topSharePercent: 100, label: 'mostly pi' }],
      },
    }),
  );
  await page.goto('/#/clients?tab=seen');
  await page.getByRole('button', { name: 'Advanced', exact: true }).click();
  await expect(page.getByTestId('affinity-head')).toBeVisible();
  await expect(page.getByTestId('affinity').first()).toContainText('mostly pi');
  await page.getByTestId('affinity-head').getByRole('button').click();
  await expect(page.getByTestId('help-panel')).toContainText('may still have a second one configured');
  await page.keyboard.press('Escape');
  await page.getByRole('button', { name: 'Simple', exact: true }).click();
  await page.unroute('**/api/v1/clients/affinity**');
  for (let i = problems.length - 1; i >= 0; i--) if (/status of 409/.test(problems[i])) problems.splice(i, 1);
});

// REQ: CLU-001 (ADR-155, issue #5) — a node is removed from the Cluster page (a stubbed cluster
// of five): no Remove on the primary or this node; a down node is checked (the notes the
// primary gives, the voters left) and removed without force; a node that is up needs the box
// ticked, and the request then carries force; a node the page shows down but the primary says
// is up (409 node_is_up) gets the box too.
test('clu_001 a stale node can be removed from the Cluster page', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const member = (nodeId: string, site: string, o: Record<string, unknown> = {}) => ({
    nodeId, site, ephemeral: false, witness: false, protocol: 4, role: 'replica', thisNode: false, eligible: true, version: '0.7.0',
    up: true, connected: true, link: 'inbound', lastSeenSecondsAgo: 1, rttMs: 3, configSeq: 9, configLag: 0, ready: true,
    qps: 10, servfailPercent: 0, upstreamP90Ms: 12, uptimeSeconds: 3600, ...o,
  });
  const gone = { up: false, connected: false, ready: false, link: 'none', lastSeenSecondsAgo: 86_400 };
  let nodes = [
    member('id-k8s', 'k8s', { role: 'primary' }),
    member('id-pi', 'home-pi', { thisNode: true, link: 'self', rttMs: null }),
    member('id-old', 'old-pi', gone),
    member('id-nas', 'nas-box'),
    member('id-lab', 'lab-box', gone),
  ];
  // What the primary knows: the node ID, its site, whether it is up, and the voters left.
  const truth: Record<string, { site: string; up: boolean; after: number }> = {
    'id-old': { site: 'old-pi', up: false, after: 4 },
    'id-nas': { site: 'nas-box', up: true, after: 2 },
    'id-lab': { site: 'lab-box', up: true, after: 2 },
  };
  const key =
    'It was an eligible node, so it holds a copy of the cluster key. If it is lost or cannot be trusted, rotate the cluster CA (wayline cluster rotate-ca).';
  const problem = (status: number, code: string, detail: string) => ({
    type: `https://wayline.dev/problems/${code}`, title: code, status, code, detail, hint: 'Stop it first, or tick the box.',
  });
  const calls: string[] = [];
  const isRemoval = (url: URL) => url.pathname.startsWith('/api/v1/cluster/nodes/');
  const onRemoval = (route: Route) => {
    const req = route.request();
    const u = new URL(req.url());
    const id = decodeURIComponent(u.pathname.split('/').pop() ?? '');
    calls.push(`${req.method()} ${id}${u.search}`);
    const t = truth[id];
    if (!t || req.method() !== 'DELETE') return route.fulfill({ status: 404, json: problem(404, 'node_unknown', `no cluster member has the ID ${id}`) });
    if (t.up && u.searchParams.get('force') !== 'true') return route.fulfill({ status: 409, json: problem(409, 'node_is_up', `${id} is up`) });
    const dry = u.searchParams.get('dryRun') === 'true';
    if (!dry) nodes = nodes.filter((n) => n.nodeId !== id);
    return route.fulfill({
      json: {
        nodeId: id, site: t.site, up: t.up, eligible: true, witness: false, ephemeral: false, heldClusterKey: true,
        votersAfter: t.after, automaticFailoverAfter: t.after >= 3, removed: !dry,
        notes: t.after >= 3 ? [key] : [key, 'Automatic failover needs three voters, so it turns into manual.'],
      },
    });
  };
  const isCluster = (url: URL) => url.pathname === '/api/v1/cluster';
  const onCluster = (route: Route) =>
    route.fulfill({
      json: {
        enabled: true, clusterId: 'c1', name: 'home', thisNode: 'id-pi', newestConfigSeq: 9, healthy: true, checks: [],
        events: [], conflicts: [], authority: 'primary', nodes,
        failover: { mode: 'auto', active: true, voters: 5, reachableVoters: 3, leaseHeld: false, votedEpoch: 0 },
      },
    });
  await page.route(isCluster, onCluster);
  await page.route('**/api/v1/cluster/rollout', (route) =>
    route.fulfill({ json: { fromPrimary: true, canaries: [], bakeSecs: 300, stable: '0.7.0', stage: 'none', nodes: [] } }),
  );
  await page.route('**/api/v1/cluster/versions', (route) => route.fulfill({ json: { items: [], history: 20 } }));
  await page.route(isRemoval, onRemoval);
  try {
    await page.goto('/#/cluster');
    const row = (site: string) => page.getByTestId('cluster-node').filter({ hasText: site });
    const form = page.getByTestId('node-remove-form');
    const confirm = form.getByTestId('node-remove-confirm');
    await expect(row('lab-box')).toBeVisible();
    // Never on the primary, and never on the node serving this page.
    await expect(row('k8s').getByTestId('node-remove-open')).toHaveCount(0);
    await expect(row('home-pi').getByTestId('node-remove-open')).toHaveCount(0);

    // A node that is down: the dry run's notes first, no box, removed without force.
    await row('old-pi').getByTestId('node-remove-open').click();
    await expect(form).toContainText('Remove old-pi from the cluster?');
    await expect(form.getByTestId('node-remove-id')).toHaveText('id-old');
    const preview = form.getByTestId('node-remove-preview');
    await expect(preview).toContainText('4 voters left; automatic failover stays on.');
    await expect(preview).toContainText('holds a copy of the cluster key');
    await expect(form.getByTestId('node-remove-force')).toHaveCount(0);
    await expect(confirm).toBeEnabled();
    await confirm.click();
    await expect(page.getByTestId('node-remove-note')).toContainText('old-pi (id-old) was removed from the cluster.');
    await expect(page.getByTestId('node-remove-note')).toContainText('rotate the cluster CA');
    await expect(form).toHaveCount(0);
    await expect(row('old-pi')).toHaveCount(0);
    expect(calls).toEqual(['DELETE id-old?dryRun=true', 'DELETE id-old']);

    // A node that is up: the box must be ticked, and the request carries force.
    calls.length = 0;
    await row('nas-box').getByTestId('node-remove-open').click();
    await expect(form.getByTestId('node-remove-preview')).toContainText('2 voters left; automatic failover turns into manual.');
    await expect(form.getByTestId('node-remove-preview')).toContainText('needs three voters');
    await expect(confirm).toBeDisabled();
    await form.getByTestId('node-remove-force').check();
    await expect(confirm).toBeEnabled();
    await confirm.click();
    await expect(page.getByTestId('node-remove-note')).toContainText('nas-box (id-nas) was removed from the cluster.');
    await expect(row('nas-box')).toHaveCount(0);
    expect(calls).toEqual(['DELETE id-nas?dryRun=true&force=true', 'DELETE id-nas?force=true']);

    // Shown down, but the primary says up (409 node_is_up): the box appears, Cancel changes nothing.
    calls.length = 0;
    await row('lab-box').getByTestId('node-remove-open').click();
    await expect(form.getByTestId('node-remove-force')).toBeVisible();
    await expect(form.getByTestId('node-remove-preview')).toContainText('2 voters left');
    await expect(confirm).toBeDisabled();
    await form.getByRole('button', { name: 'Cancel' }).click();
    await expect(form).toHaveCount(0);
    await expect(row('lab-box')).toBeVisible();
    expect(calls).toEqual(['DELETE id-lab?dryRun=true', 'DELETE id-lab?dryRun=true&force=true']);
  } finally {
    await page.unroute(isRemoval, onRemoval);
    await page.unroute('**/api/v1/cluster/rollout');
    await page.unroute('**/api/v1/cluster/versions');
    await page.unroute(isCluster, onCluster);
    for (let i = problems.length - 1; i >= 0; i--) if (/status of 409/.test(problems[i])) problems.splice(i, 1);
  }
});

// REQ: OBS-037 — internal names: reverse lookups of private addresses count under Top domains
// → Internal, not Internet.
test('obs_037 internal names', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  for (let i = 0; i < 3; i++) await query('20.1.168.192.in-addr.arpa', 12).catch(() => -1);
  await page.goto('/#/');
  const card = listOf('Top domains');
  const ptr = card.getByRole('link', { name: '20.1.168.192.in-addr.arpa', exact: true });
  await expect(card.getByRole('button', { name: 'Internet', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(async () => {
    await page.reload();
    await card.getByTestId('domains-internal-tab').click();
    await expect(ptr).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await card.getByRole('button', { name: 'Internet', exact: true }).click();
  await expect(ptr).toHaveCount(0);
});

// REQ: OBS-039 (ADR-167) — domain icons: a brand tile for a name the map knows (Netflix), a monogram
// or a house for the rest. The Domain icons card (Settings → Account) picks Brand and monogram,
// Monogram only (no brand tile) or Off, and Default (20 px) or Small (16 px); the choice is kept for
// this user in this browser. The glyphs are a lazy chunk: loading it must not trip the CSP.
test('obs_039 domain icons', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await query('www.netflix.com').catch(() => -1);
  const row = () => page.locator('tbody tr').filter({ hasText: 'www.netflix.com' }).first();
  const mark = () => row().getByTestId('domain-icon');
  await page.goto('/#/queries?name=www.netflix.com');
  await expect(async () => {
    await page.reload();
    await expect(mark()).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  await expect(mark()).toHaveAttribute('data-kind', 'brand');
  await expect(mark()).toHaveAttribute('data-size', '20');
  await expect(mark()).toHaveAttribute('title', 'Netflix');

  await page.goto('/#/settings?tab=account');
  const card = page.getByTestId('icons-card');
  const icons = card.getByTestId('domain-icon');
  await expect(icons).toHaveCount(3);
  await expect(icons.nth(0)).toHaveAttribute('data-kind', 'brand');
  await expect(icons.nth(1)).toHaveAttribute('data-kind', 'mono');
  await expect(icons.nth(2)).toHaveAttribute('data-kind', 'house');
  await card.getByRole('button', { name: 'Monogram only' }).click();
  await expect(icons.nth(0)).toHaveAttribute('data-kind', 'mono');
  await card.getByRole('button', { name: 'Small', exact: true }).click();
  for (let i = 0; i < 3; i++) await expect(icons.nth(i)).toHaveAttribute('data-size', '16');
  await card.getByRole('button', { name: 'Off', exact: true }).click();
  await expect(icons).toHaveCount(0);
  await expect(card.getByRole('button', { name: 'Small', exact: true })).toBeDisabled();

  // Kept for this user in this browser, and drawn nowhere while it is Off.
  await page.reload();
  await expect(card.getByRole('button', { name: 'Off', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await page.goto('/#/queries?name=www.netflix.com');
  await expect(row()).toBeVisible();
  await expect(mark()).toHaveCount(0);

  // Back to the defaults, for whatever runs next.
  await page.goto('/#/settings?tab=account');
  await card.getByRole('button', { name: 'Brand and monogram', exact: true }).click();
  await card.getByRole('button', { name: 'Default', exact: true }).click();
  await expect(icons.nth(0)).toHaveAttribute('data-kind', 'brand');
  await expect(icons.nth(0)).toHaveAttribute('data-size', '20');
});

// REQ: API-005, NFR-001 (ADR-168) — the UI is embedded gzipped only: a browser gets the stored
// file with `Content-Encoding: gzip`, and a client that doesn't accept gzip gets the same file
// inflated. Both are the page, and the page's script comes either way.
test('api_005 the UI is served gzipped, and plain to a client that does not accept gzip', async () => {
  const r = page.request;
  const gz = await r.get('/', { headers: { 'accept-encoding': 'gzip' } });
  expect(gz.status()).toBe(200);
  expect(gz.headers()['content-encoding']).toBe('gzip');
  const plain = await r.get('/', { headers: { 'accept-encoding': 'identity' } });
  expect(plain.status()).toBe(200);
  expect(plain.headers()['content-encoding']).toBeUndefined();
  const html = await plain.text();
  expect(html).toContain('<title>Wayline');
  expect(await gz.text()).toBe(html);
  const src = /src="(\/assets\/[^"]+\.js)"/.exec(html)?.[1];
  expect(src, 'index.html names its script').toBeTruthy();
  const js = await r.get(src as string, { headers: { 'accept-encoding': 'identity' } });
  expect(js.status()).toBe(200);
  expect(js.headers()['content-encoding']).toBeUndefined();
  expect(js.headers()['content-type']).toContain('javascript');
  expect((await js.body()).length).toBeGreaterThan(100_000);
});

// REQ: FLT-005, FLT-017 (GitHub issue #73) — the quick rule form offers what a rule can use. A rule
// names a configured device, an IP, or a CIDR, never a name a router or a device gives an address,
// so the Why? drawer fills in the configured device the row is (the explanation's, or the one the
// log names when the device's own keys don't rule this address out), else the address, and shows the
// discovered name beside it as a label (never as the value). A Kubernetes pod starts as a rule for
// its group only where an operator placed the workload in one, and that group is today's. The
// names here are announced over mDNS (the test port) or come from the Kubernetes fixture; every
// address is loopback.
async function announceMdns(host: string, ip: [number, number, number, number]) {
  const { createSocket } = await import('node:dgram');
  const label = (s: string) => [Buffer.from([s.length]), Buffer.from(s)];
  const msg = Buffer.concat([
    Buffer.from([0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
    ...label(host),
    ...label('local'),
    Buffer.from([0, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, ...ip]),
  ]);
  const sock = createSocket('udp4');
  await new Promise<void>((done) => sock.send(msg, 15353, '127.0.0.1', () => done()));
  sock.close();
}

/** Asks `name` as `client` and waits until the log's newest row for them is that query (the log is read from flushed files, a second behind; an older row of the same name must not be the one found). */
async function askAndWaitForRow(client: string, name: string) {
  // The blocklist compiles in the background after start (DNS never waits for it).
  await expect
    .poll(async () => (await (await page.request.get('/api/v1/system/info')).json()).filterSnapshot ?? null, { timeout: 30_000 })
    .not.toBeNull();
  const sent = Date.now() * 1000;
  // (A group's answer settings may change the answer; the row in the log is what matters here.)
  await query(name, 1, 15354, client).catch(() => -1);
  await expect
    .poll(
      async () => {
        const r = await page.request.get(`/api/v1/queries?client=${client}&name=${name}&match=exact&from=-1h&limit=1`);
        return ((await r.json()).items?.[0]?.tsUnixMicros ?? 0) >= sent;
      },
      { timeout: 20_000 },
    )
    .toBe(true);
}

/**
 * The log's newest row for `client` and `name` (showing `shows`) is open in the Why? drawer. With
 * `ask: false` no query is made: the row already there is used (it may be old). `before` runs just
 * before Why? is pressed.
 */
async function whyDrawerFor(client: string, shows: string, name = 'ads.e2e.test', opts: { ask?: boolean; before?: () => void } = {}) {
  await page.setViewportSize({ width: 1280, height: 800 });
  if (opts.ask ?? true) await askAndWaitForRow(client, name);
  await page.goto(`/#/queries?client=${client}&name=${name}&match=exact`);
  await expect(async () => {
    await page.reload();
    await expect(page.getByRole('button', { name: 'Explain & rule' }).first()).toBeVisible({ timeout: 2000 });
    await expect(page.locator('table.log tbody')).toContainText(shows, { timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  opts.before?.();
  await page.getByRole('button', { name: 'Explain & rule' }).first().click();
  return page.getByTestId('quick-rule-form');
}

/** The rules the API holds, and removing them all (each test's cleanup). */
async function rulesNow() {
  const r = await page.request.get('/api/v1/rules');
  return (await r.json()).items as { id: string; devices: string[]; groups: string[]; action: string }[];
}
const csrfToken = async () => (await (await page.request.get('/api/v1/auth/status')).json()).csrfToken as string;
async function removeRules() {
  const csrf = await csrfToken();
  for (const r of await rulesNow()) await page.request.delete(`/api/v1/rules/${encodeURIComponent(r.id)}`, { headers: { 'x-csrf-token': csrf } });
}
/** The form's own check (a dry run under `r-check-…`), answered with `status`; start waiting BEFORE the change that asks. */
const checkAnswered = (status: number) =>
  page.waitForResponse(
    (r) => r.request().method() === 'PUT' && r.url().includes('/api/v1/rules/r-check-') && r.url().includes('dryRun=true') && r.status() === status,
    { timeout: 15_000 },
  );
const deviceField = (form: ReturnType<Page['getByTestId']>) => form.getByRole('combobox', { name: 'Device', exact: true });
const whySeen = (form: ReturnType<Page['getByTestId']>) => form.getByTestId('quick-rule-seen-as');
/** jellyfin (127.0.0.81) has no group of its own until a rule puts it in one; the earlier flt_017 test left one. */
async function unplaceJellyfin() {
  const csrf = await csrfToken();
  const gone = await page.request.delete('/api/v1/kubernetes/map/media/deploy/jellyfin', { headers: { 'x-csrf-token': csrf } });
  expect([200, 404]).toContain(gone.status());
  await expect
    .poll(async () => (await (await page.request.get('/api/v1/explain?name=ads.e2e.test&client=127.0.0.81')).json()).client.workload?.groupFrom, { timeout: 20_000 })
    .toBe('none');
}
async function placeJellyfin(group: string) {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/kubernetes/map/media/deploy/jellyfin', { headers: { 'x-csrf-token': csrf }, data: { group } });
  expect(put.status()).toBe(200);
  await expect
    .poll(async () => (await (await page.request.get('/api/v1/explain?name=ads.e2e.test&client=127.0.0.81')).json()).client.groups?.[0], { timeout: 20_000 })
    .toBe(group);
}

test('flt_005_quick_rule_prefill_unnamed_device_uses_address', async () => {
  await announceMdns('lgwebostv-e2e', [127, 0, 0, 31]);
  // Every request the form makes to check a rule, from now on.
  const checks: string[] = [];
  const watch = (r: { method(): string; url(): string }) => {
    if (r.method() === 'PUT' && r.url().includes('/api/v1/rules/r-check-')) checks.push(r.url());
  };
  page.on('request', watch);
  try {
    const form = await whyDrawerFor('127.0.0.31', 'lgwebostv-e2e');
    // The log calls it by the name it announces; a rule can't name that, so the field holds the address.
    await expect(deviceField(form)).toHaveValue('127.0.0.31');
    await expect(deviceField(form)).toHaveAttribute('placeholder', 'named device, IP, or network');
    const seen = whySeen(form);
    await expect(seen).toContainText('127.0.0.31 (shown in the log as lgwebostv-e2e).');
    await expect(seen).toContainText(
      'A rule for an address stops matching when the address changes: reserve the address in your router, or name the device so you change one place, not every rule.',
    );
    await expect(seen).toContainText('It applies to every device that connects from that address.');
    // The label makes no claim about where the name comes from, nor that naming the device keeps a rule working.
    await expect(seen).not.toContainText('as your router');
    await expect(seen).not.toContainText('make rules follow');
    await expect(seen.locator('bdi')).toHaveText('lgwebostv-e2e');
    // The pre-fill is valid by construction: opening the drawer asks the server for no check. (The
    // check waits 400 ms after the last change; twice that, with no request, shows none is scheduled.
    // This can miss a regression but cannot fail on a slow machine.)
    await page.waitForTimeout(900);
    expect(checks, 'no dry run on open').toEqual([]);
    await form.getByRole('button', { name: 'Save rule' }).click();
    await expect(page.getByTestId('quick-rule-saved')).toContainText('allowed for');
    expect((await rulesNow()).map((r) => r.devices)).toEqual([['127.0.0.31']]);
    await page.keyboard.press('Escape');
  } finally {
    page.off('request', watch);
    await removeRules();
  }
});

test('flt_005_quick_rule_prefill_address_without_a_name_has_no_dangling_sentence', async () => {
  const form = await whyDrawerFor('127.0.0.36', '127.0.0.36');
  await expect(deviceField(form)).toHaveValue('127.0.0.36');
  // Nothing to say about a name: the label starts with the point, not with an address and a full stop.
  await expect(whySeen(form)).toHaveText(/^\s*A rule for an address stops matching when the address changes: reserve the address in your router/);
  await expect(whySeen(form)).not.toContainText('shown in the log as');
});

test('flt_005_quick_rule_prefill_named_device_uses_name', async () => {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/clients/e2e-lg-tv', {
    headers: { 'x-csrf-token': csrf },
    data: { match: ['127.0.0.32'], groups: ['lab'] },
  });
  expect(put.status()).toBe(200);
  try {
    const form = await whyDrawerFor('127.0.0.32', 'e2e-lg-tv');
    // A configured device is what a rule names: the field holds its name, not the address.
    await expect(deviceField(form)).toHaveValue('e2e-lg-tv');
    await expect(whySeen(form)).toContainText('127.0.0.32 is your device “e2e-lg-tv”.');
    await expect(whySeen(form)).not.toContainText('stops matching');
    await form.getByRole('button', { name: 'Save rule' }).click();
    await expect(page.getByTestId('quick-rule-saved')).toContainText('allowed for');
    expect((await rulesNow()).map((r) => r.devices)).toEqual([['e2e-lg-tv']]);
    await page.keyboard.press('Escape');
  } finally {
    await removeRules();
    expect((await page.request.delete('/api/v1/clients/e2e-lg-tv', { headers: { 'x-csrf-token': csrf } })).status()).toBe(200);
  }
});

// Review F1 (cluster): the explanation comes from the node serving the UI, the row's name from the
// node that answered it. A device that node recognized by a MAC address (its keys here are only a
// MAC: this node can't tell it from any other address) is still the configured device the log
// names: the explanation (stubbed: a node that can't see the LAN has no device) and the row's name
// (stubbed: the answering node's) are the two nodes' words, and the field holds the configured name,
// never the address with a source label. This stub test proves the form's decision for such an
// answer; two real nodes are not run here.
test('flt_005_quick_rule_prefill_configured_name_from_the_log_when_explain_has_no_device', async () => {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/clients/e2e-mac-tv', {
    headers: { 'x-csrf-token': csrf },
    data: { match: ['02:00:00:00:00:35'], groups: ['lab'] },
  });
  expect(put.status()).toBe(200);
  let stubbed = 0;
  await page.route('**/api/v1/explain**', async (route) => {
    const real = await route.fetch();
    const body = await real.json();
    delete body.client.device; // what a node that doesn't recognize the device says
    stubbed++;
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  await page.route('**/api/v1/queries?**', async (route) => {
    const real = await route.fetch();
    const body = await real.json();
    for (const row of body.items ?? []) if (row.client === '127.0.0.35') row.clientName = 'e2e-mac-tv'; // the answering node's word
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  try {
    const form = await whyDrawerFor('127.0.0.35', 'e2e-mac-tv');
    await expect(form).toBeVisible(); // the form comes once the explanation has loaded
    expect(stubbed, 'the explanation was the stubbed one').toBeGreaterThan(0);
    await expect(deviceField(form)).toHaveValue('e2e-mac-tv');
    await expect(whySeen(form)).toContainText('127.0.0.35 is your device “e2e-mac-tv”.');
    await expect(whySeen(form)).not.toContainText('shown in the log as');
    await expect(whySeen(form)).not.toContainText('router');
    await form.getByRole('button', { name: 'Save rule' }).click();
    await expect(page.getByTestId('quick-rule-saved')).toContainText('allowed for');
    expect((await rulesNow()).map((r) => r.devices)).toEqual([['e2e-mac-tv']]);
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute('**/api/v1/explain**');
    await page.unroute('**/api/v1/queries?**');
    await removeRules();
    await page.request.delete('/api/v1/clients/e2e-mac-tv', { headers: { 'x-csrf-token': csrf } });
  }
});

// Review R1: "Name this device…" itself fills in the name the log shows, so a configured name and a
// router's or mDNS name are often the same string. Two TVs both called lg-e2e-dup: one is named (by
// its address, as the UI does), and Why? on the OTHER must not fill in the named one: the
// explanation has no device for it, and the named device's only key is the first TV's address.
test('flt_005_quick_rule_prefill_log_name_that_collides_with_a_configured_name_uses_the_address', async () => {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/clients/lg-e2e-dup', {
    headers: { 'x-csrf-token': csrf },
    data: { match: ['127.0.0.37'], groups: ['lab'] },
  });
  expect(put.status()).toBe(200);
  try {
    await announceMdns('lg-e2e-dup', [127, 0, 0, 38]);
    const form = await whyDrawerFor('127.0.0.38', 'lg-e2e-dup');
    await expect(deviceField(form)).toHaveValue('127.0.0.38');
    await expect(whySeen(form)).toContainText('127.0.0.38 (shown in the log as lg-e2e-dup).');
    await expect(whySeen(form)).not.toContainText('is your device');
    await form.getByRole('button', { name: 'Save rule' }).click();
    await expect(page.getByTestId('quick-rule-saved')).toContainText('allowed for');
    expect((await rulesNow()).map((r) => r.devices)).toEqual([['127.0.0.38']]);
    await page.keyboard.press('Escape');
  } finally {
    await removeRules();
    await page.request.delete('/api/v1/clients/lg-e2e-dup', { headers: { 'x-csrf-token': csrf } });
  }
});

test('flt_017_quick_rule_prefill_workload_uses_group', async () => {
  // postgres: its pods carry the group label (`lab`), a group an operator placed it in. A pod's
  // address changes whenever it restarts, and the form must not offer `ns/kind/name` as a device (a
  // rule can't name it): the scope is the workload's group, in a rule that blocks what the list
  // already blocks, so nothing changes if the cleanup is missed. (`lab` is also the network group of
  // every e2e client: the label's "set by a label on its pods" and the next two tests are what tell
  // a placed group from a network's.)
  const e = await (await page.request.get('/api/v1/explain?name=ads.e2e.test&client=127.0.0.83')).json();
  expect(e.client.workload.groupFrom).toBe('pod_label');
  const form = await whyDrawerFor('127.0.0.83', 'db/sts/postgres');
  await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('group');
  await expect(form.getByRole('combobox', { name: 'Group' })).toHaveValue('lab');
  await expect(deviceField(form)).toHaveCount(0);
  await expect(whySeen(form)).toContainText('db/sts/postgres is a Kubernetes workload');
  await expect(whySeen(form)).toContainText('its group, lab (set by a label on its pods): every device in it.');
  // The text follows the group actually chosen.
  await form.getByRole('combobox', { name: 'Group' }).selectOption('default');
  await expect(whySeen(form)).toContainText('whose group is lab. This rule is for default: every device in it.');
  await expect(whySeen(form)).not.toContainText('its group, default');
  await form.getByRole('combobox', { name: 'Group' }).selectOption('lab');
  // Choosing a device offers the pod's address, still not the workload's name.
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('device');
  await expect(deviceField(form)).toHaveValue('127.0.0.83');
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('group');
  await form.getByRole('button', { name: 'Block' }).click();
  await form.getByRole('button', { name: 'Save rule' }).click();
  await expect(page.getByTestId('quick-rule-saved')).toContainText('blocked for');
  const made = await rulesNow();
  expect(made.map((r) => [r.action, r.devices, r.groups])).toEqual([['block', [], ['lab']]]);
  await page.keyboard.press('Escape');
  await removeRules();
  expect(await query('ads.e2e.test')).toBe(0); // still blocked by the list
});

// Review F2: a workload with no group of its own falls to its network's group (or `default`): a rule
// for that group is a rule for every device there, so the form starts from the pod's address and
// points at "Add to group…" instead. jellyfin has no label; the earlier flt_017 test gave it a map
// rule, which this test takes away first.
test('flt_017_quick_rule_prefill_ungrouped_workload_uses_address', async () => {
  await unplaceJellyfin();
  const form = await whyDrawerFor('127.0.0.81', 'media/deploy/jellyfin');
  // Not the group: neither its network's (`lab`) nor `default`.
  await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('device');
  await expect(deviceField(form)).toHaveValue('127.0.0.81');
  await expect(form.getByRole('combobox', { name: 'Group' })).toHaveCount(0);
  await expect(whySeen(form)).toContainText('127.0.0.81 is one pod of media/deploy/jellyfin');
  await expect(whySeen(form)).toContainText('To cover all its pods, put the workload in a group first: click its name in the log, then Add to group…');
  await expect(whySeen(form)).not.toContainText('every device in it');
  await expect(form.getByRole('combobox', { name: 'Duration' })).toHaveValue('60');
  // Picking "a group" by hand says where that group comes from: the network's, not the workload's.
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('group');
  await expect(whySeen(form)).toContainText("its group, lab (its network's group): every device in it.");
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('device');
  await form.getByRole('button', { name: 'Block' }).click();
  await form.getByRole('button', { name: 'Save rule' }).click();
  await expect(page.getByTestId('quick-rule-saved')).toContainText('blocked for');
  expect((await rulesNow()).map((r) => [r.action, r.devices, r.groups])).toEqual([['block', ['127.0.0.81'], []]]);
  await page.keyboard.press('Escape');
  await removeRules();
});

// Review R2: the row remembers the group the query was logged with (jellyfin's network's, while it
// had none of its own); the explanation says what is true now. After an operator follows the form's
// own advice and puts the workload in a group, Why? on the same old row starts from that group, not
// the one on the row, and never from `lab` or `default`.
test('flt_017_quick_rule_prefill_stale_row_of_a_placed_workload_uses_todays_group', async () => {
  await unplaceJellyfin();
  await askAndWaitForRow('127.0.0.81', 'stale.cache.e2e.test');
  const logged = await (await page.request.get('/api/v1/queries?client=127.0.0.81&name=stale.cache.e2e.test&match=exact&from=-1h&limit=1')).json();
  expect(logged.items[0].group, 'the row was logged while jellyfin had no group of its own').toBe('lab');
  await placeJellyfin('ipv6only');
  try {
    const form = await whyDrawerFor('127.0.0.81', 'media/deploy/jellyfin', 'stale.cache.e2e.test', { ask: false });
    await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('group');
    await expect(form.getByRole('combobox', { name: 'Group' })).toHaveValue('ipv6only');
    await expect(whySeen(form)).toContainText('its group, ipv6only (set by a rule): every device in it.');
    await expect(whySeen(form)).not.toContainText('its group, lab');
    await page.keyboard.press('Escape');
  } finally {
    await unplaceJellyfin();
  }
});

// Review F2/R3: a workload an operator put in a group with a rule (`map`) starts as a rule for that
// group, and the group is not its network's (`lab`): the label says a rule set it. The name was never
// asked before, so no older row can stand in for the new one.
test('flt_017_quick_rule_prefill_workload_placed_by_a_rule_uses_its_group', async () => {
  await placeJellyfin('ipv6only');
  try {
    const form = await whyDrawerFor('127.0.0.81', 'media/deploy/jellyfin', 'placed.cache.e2e.test');
    await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('group');
    await expect(form.getByRole('combobox', { name: 'Group' })).toHaveValue('ipv6only');
    await expect(whySeen(form)).toContainText('its group, ipv6only (set by a rule): every device in it.');
    await page.keyboard.press('Escape');
  } finally {
    await unplaceJellyfin();
  }
});

// Review N1: with a MAC address in its keys a device could be anyone's, so the log's name for an
// address counts as that device only when this node's explanation doesn't know the address's own MAC
// (the answering node may have seen it) or knows exactly the device's. Two same-named devices on a
// node that sees MACs: device A is keyed by MAC 0a, this address's MAC is 0b. This is the host
// networked Pi: the explanation has no device but does have the MAC.
test('flt_005_quick_rule_prefill_mac_keyed_device_of_the_same_name_is_not_this_address', async () => {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/clients/lg-e2e-mac', {
    headers: { 'x-csrf-token': csrf },
    data: { match: ['02:00:00:00:00:0a'], groups: ['lab'] },
  });
  expect(put.status()).toBe(200);
  let explainMac = '02:00:00:00:00:0b';
  await page.route('**/api/v1/explain**', async (route) => {
    const real = await route.fetch();
    const body = await real.json();
    delete body.client.device;
    body.client.mac = explainMac; // what this node's neighbor table says for the address
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  try {
    await announceMdns('lg-e2e-mac', [127, 0, 0, 40]);
    const form = await whyDrawerFor('127.0.0.40', 'lg-e2e-mac');
    await expect(deviceField(form)).toHaveValue('127.0.0.40');
    await expect(whySeen(form)).toContainText('127.0.0.40 (shown in the log as lg-e2e-mac).');
    await expect(whySeen(form)).not.toContainText('is your device');
    await page.keyboard.press('Escape');
    // The address's MAC is the device's (in the other spelling): it is that device.
    explainMac = '02-00-00-00-00-0A';
    const same = await whyDrawerFor('127.0.0.40', 'lg-e2e-mac', 'ads.e2e.test', { ask: false });
    await expect(deviceField(same)).toHaveValue('lg-e2e-mac');
    await expect(whySeen(same)).toContainText('127.0.0.40 is your device “lg-e2e-mac”.');
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute('**/api/v1/explain**');
    await page.request.delete('/api/v1/clients/lg-e2e-mac', { headers: { 'x-csrf-token': csrf } });
  }
});

// Review N1: which client ID a query used is not something the form can tell, so a device keyed only
// by an ID is never filled in because its name matches the log's.
test('flt_005_quick_rule_prefill_id_keyed_device_of_the_same_name_is_not_this_address', async () => {
  const csrf = await csrfToken();
  const put = await page.request.put('/api/v1/clients/lg-e2e-id', {
    headers: { 'x-csrf-token': csrf },
    data: { match: ['id:lg-e2e-id'], groups: ['lab'] },
  });
  expect(put.status()).toBe(200);
  try {
    await announceMdns('lg-e2e-id', [127, 0, 0, 41]);
    const form = await whyDrawerFor('127.0.0.41', 'lg-e2e-id');
    await expect(deviceField(form)).toHaveValue('127.0.0.41');
    await expect(whySeen(form)).toContainText('127.0.0.41 (shown in the log as lg-e2e-id).');
    await expect(whySeen(form)).not.toContainText('is your device');
    await page.keyboard.press('Escape');
  } finally {
    await page.request.delete('/api/v1/clients/lg-e2e-id', { headers: { 'x-csrf-token': csrf } });
  }
});

// Review N2: whether a row is a pod comes from the explanation's workload, not from the shape of the
// name: a router or a device may call itself `lab/ns/alias`, and that is no pod. The pre-fill and the
// scope don't change with the shape; only the advice does: a name of that shape may be a pod this node
// doesn't know about, and "reserve the address in your router" is wrong advice for a pod.
test('flt_017_quick_rule_prefill_name_shaped_like_a_workload_is_not_a_pod_without_the_explanation', async () => {
  await page.route('**/api/v1/queries?**', async (route) => {
    const real = await route.fetch();
    const body = await real.json();
    for (const row of body.items ?? []) if (row.client === '127.0.0.42') row.clientName = 'lab/ns/alias';
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  try {
    const form = await whyDrawerFor('127.0.0.42', 'lab/ns/alias');
    await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('device');
    await expect(deviceField(form)).toHaveValue('127.0.0.42');
    await expect(whySeen(form)).toContainText('127.0.0.42 (shown in the log as lab/ns/alias).');
    await expect(whySeen(form)).not.toContainText('one pod of');
    await expect(whySeen(form)).toContainText("This looks like a Kubernetes pod this node doesn't know about: a pod's address changes whenever it restarts, so use the group an operator placed it in, not the address.");
    await expect(whySeen(form)).not.toContainText('reserve the address in your router');
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute('**/api/v1/queries?**');
  }
});

// Review S1: the explanation does not wait for the list of devices (a federated read), the form
// takes the list once (it does not ask again), and someone who can't make rules is not asked for it.
test('flt_005_quick_rule_why_explanation_does_not_wait_for_the_device_list', async () => {
  let release = () => {};
  const gate = new Promise<void>((resolve) => (release = resolve));
  let asked = 0;
  await page.route('**/api/v1/clients', async (route) => {
    asked++;
    await gate;
    await route.continue();
  });
  try {
    // (Counted from the press of Why?: nothing else on the page asks for the list.)
    const form = await whyDrawerFor('127.0.0.36', '127.0.0.36', 'ads.e2e.test', { before: () => (asked = 0) });
    // The explanation is there while the list is held back; the form is not yet.
    await expect(page.getByText('Explains how this query would be handled now')).toBeVisible();
    await expect(form).toHaveCount(0);
    release();
    await expect(form).toBeVisible();
    expect(asked, 'the device list was asked for once, by the drawer; the form took it from there').toBe(1);
  } finally {
    release();
    await page.unroute('**/api/v1/clients');
  }
});

test('flt_005_quick_rule_viewer_why_drawer_asks_no_device_list', async ({ browser }) => {
  await askAndWaitForRow('127.0.0.39', 'ads.e2e.test'); // a row of its own, so this test needs no other
  const ctx = await browser.newContext();
  const vp = await ctx.newPage();
  try {
    await vp.goto('http://127.0.0.1:18054/');
    await vp.getByLabel('Username', { exact: true }).fill(VIEWER.user);
    await vp.getByLabel('Password', { exact: true }).fill(VIEWER.pass);
    await vp.getByRole('button', { name: 'Sign in' }).click();
    await expect(vp.getByRole('heading', { name: 'Dashboard' })).toBeVisible({ timeout: 30_000 });
    await vp.goto('http://127.0.0.1:18054/#/queries?client=127.0.0.39&name=ads.e2e.test&match=exact');
    await expect(vp.getByRole('button', { name: 'Explain & rule' }).first()).toBeVisible({ timeout: 20_000 });
    const lists: string[] = [];
    vp.on('request', (r) => {
      // REQ: FLT-005, FLT-006 (issue #95) — nor for the address's identity, which only the form's MAC hint reads.
      const path = new URL(r.url()).pathname;
      if (path === '/api/v1/clients' || path.endsWith('/identity')) lists.push(r.url());
    });
    await vp.getByRole('button', { name: 'Explain & rule' }).first().click();
    await expect(vp.getByText('Explains how this query would be handled now')).toBeVisible();
    await expect(vp.getByTestId('quick-rule-form')).toHaveCount(0); // a viewer makes no rules
    await vp.waitForTimeout(500); // a request the drawer would still make would have been made
    expect(lists, 'a viewer is not asked for the list of devices, nor for the identity').toEqual([]);
  } finally {
    await ctx.close();
  }
});

test('flt_005_quick_rule_refusal_shows_before_save', async () => {
  // A name an announcing device gives itself isn't a rule target: the form says so while the
  // person types (a dry run), and says which address it is.
  await announceMdns('tv-lounge-e2e', [127, 0, 0, 34]);
  await expect
    .poll(async () => JSON.stringify(await (await page.request.get('/api/v1/dhcp/leases')).json()), { timeout: 20_000 })
    .toContain('tv-lounge-e2e');
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/rules');
  const form = page.getByTestId('quick-rule-form');
  const device = deviceField(form);
  const check = form.getByTestId('quick-rule-check');
  await form.getByRole('textbox', { name: 'Domain' }).fill('scan.e2e.test');
  await form.getByRole('combobox', { name: 'Applies to' }).selectOption('device');
  // The browser logs each 422; they're the answers this test is after, not page problems. Each step
  // below waits for the server's answer to the check it caused before it asserts, and the last wait
  // is for a 200, which comes after every 422's console message.
  expectedRefusal = /status of 422/;
  try {
    let answered = checkAnswered(422);
    await device.fill('tv-lounge-e2e');
    await answered;
    await expect(check).toContainText("`tv-lounge-e2e` isn't a named device (`[[client]]`), an IP, or a CIDR");
    await expect(check).toContainText('`tv-lounge-e2e` is what 127.0.0.34 calls itself.');
    await expect(check).toContainText('Use the address, or name the device first (Clients → its address → Name this device…) and use that name.');
    // A polite live region tied to the field, not an alert that is inserted again on each pause.
    await expect(check).toHaveAttribute('role', 'status');
    await expect(form.getByRole('alert')).toHaveCount(0);
    await expect(device).toHaveAttribute('aria-invalid', 'true');
    const described = await check.getAttribute('id');
    expect(described).toBeTruthy();
    await expect(device).toHaveAttribute('aria-describedby', described as string);
    // The address is accepted: the server answers 200 and the refusal is gone.
    answered = checkAnswered(200);
    await device.fill('127.0.0.34');
    await answered;
    await expect(check).toHaveText('');
    await expect(device).not.toHaveAttribute('aria-invalid', 'true');
    // And a string no table knows is refused with the plain hint.
    answered = checkAnswered(422);
    await device.fill('no-such-device');
    await answered;
    await expect(check).toContainText("`no-such-device` isn't a named device");
    await expect(check).not.toContainText('calls itself');
    // A refusal at Save shows where it is, and correcting the value clears it (not at the next Save).
    const saveRefused = page.waitForResponse(
      (r) => r.request().method() === 'PUT' && r.url().includes('/api/v1/rules/r-') && !r.url().includes('dryRun=true') && r.status() === 422,
      { timeout: 15_000 },
    );
    await form.getByRole('button', { name: 'Save rule' }).click();
    await saveRefused;
    await expect(form.getByRole('alert')).toContainText("`no-such-device` isn't a named device");
    answered = checkAnswered(200);
    await device.fill('127.0.0.34');
    await expect(form.getByRole('alert')).toHaveCount(0);
    await answered;
    await expect(check).toHaveText('');
  } finally {
    expectedRefusal = null;
  }
  expect(await rulesNow()).toEqual([]); // checking saves nothing, and the refused Save saved nothing
});

// REQ: API-010, FLT-006 (ADR-183) — "Name this device…" and the MAC address a router reports. What the
// server says about how an address is recognized (`recognition` in its identity) is put in the answer
// the dialog reads (the e2e node has no router): the dialog is what these tests are about, the server's
// half is tested where the server is (`api_010_recognition_*`, `routers-e2e.sh`). Each test asks as its
// own loopback address, so the address is in "Seen in the last hour", and removes what it made.
async function recognizeAs(ip: string, recognition: Record<string, unknown>) {
  await page.route(`**/api/v1/clients/${ip}/identity`, async (route) => {
    const real = await route.fetch();
    await route.fulfill({ json: { ...(await real.json()), recognition } });
  });
}
/** The "Seen in the last hour" row of `ip`, once the node has counted its query. */
async function seenRowOf(ip: string) {
  await page.setViewportSize({ width: 1280, height: 800 });
  await query('mac.e2e.test', 1, 15354, ip).catch(() => -1);
  await page.goto('/#/clients');
  const row = page.locator('section.card', { hasText: 'Seen in the last hour' }).locator('tbody tr', { hasText: ip });
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  return row;
}
/** Opens "Name this device…" for `ip` from its row. */
async function openNaming(ip: string) {
  const row = await seenRowOf(ip);
  await row.getByRole('button', { name: ip, exact: true }).click();
  await row.getByRole('menuitem', { name: 'Name this device…' }).click();
}
const deviceNow = async (name: string) =>
  ((await (await page.request.get('/api/v1/clients')).json()).items as { name: string; match: string[]; groups: string[] }[]).find((c) => c.name === name);
async function removeDevice(name: string) {
  const csrf = await csrfToken();
  await page.request.delete(`/api/v1/clients/${encodeURIComponent(name)}`, { headers: { 'x-csrf-token': csrf } });
}

test('api_010 name this device offers its MAC address when the router knows it', async () => {
  const ip = '127.0.0.91';
  const mac = '02:00:00:00:00:91';
  await recognizeAs(ip, { identifiedBy: 'default', mac, macFrom: 'router', macRandomized: true });
  try {
    await openNaming(ip);
    const by = page.getByTestId('recognize-by');
    await expect(by).toBeVisible();
    // A router's MAC is what the form starts with: the device follows it when its address changes.
    await expect(by.getByRole('radio', { name: /Its MAC address/ })).toBeChecked();
    await expect(by.getByRole('radio', { name: /This address/ })).not.toBeChecked();
    await expect(by).toContainText(`Its MAC address, ${mac} (from your router): follows the device when its address changes, while your router still reports this MAC at one address (IPv4 only)`);
    await expect(by).toContainText(`This address, ${ip}: stops matching if the device gets another address (a DHCP reservation in your router keeps it)`);
    await expect(page.getByTestId('mac-reason')).toHaveCount(0);
    // A made-up ("private") address is said to be one, and a MAC alone is said to leave some views out.
    await expect(page.getByTestId('mac-randomized')).toContainText('This is a private Wi-Fi address the device made up.');
    // REQ: FLT-006 (ADR-211) — the guess and the look-ups by name follow the MAC, so only these are left out.
    await expect(page.getByTestId('mac-only-limits')).toHaveText(
      "With only a MAC address, this device isn't covered by its group's anomaly mutes or by change previews and simulations.",
    );
    await page.getByLabel('Name', { exact: true }).fill('e2e-macdev');
    await expect(page.getByTestId('change-preview')).toContainText(`Queries from this device (${mac}, now at ${ip}) will show “e2e-macdev”`);
    const put = page.waitForRequest((r) => r.method() === 'PUT' && r.url().endsWith('/api/v1/clients/e2e-macdev') && !r.url().includes('dryRun'));
    await page.getByRole('button', { name: 'Save' }).click();
    // The device is saved by the MAC alone: no key for the address it has now.
    expect((await put).postDataJSON().match).toEqual([mac]);
    await expect(page.getByRole('status').filter({ hasText: 'Saved.' })).toBeVisible();
    expect(await deviceNow('e2e-macdev')).toMatchObject({ match: [mac] });
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
    await removeDevice('e2e-macdev');
  }
});

test('api_010 a device named by MAC is edited, not overwritten', async () => {
  const ip = '127.0.0.92';
  const mac = '02:00:00:00:00:92';
  const csrf = await csrfToken();
  const made = await page.request.put('/api/v1/clients/e2e-roamer', { headers: { 'x-csrf-token': csrf }, data: { match: [mac], groups: ['default'] } });
  expect(made.status()).toBe(200);
  await recognizeAs(ip, { device: 'e2e-roamer', identifiedBy: 'router_mac', mac, macFrom: 'router' });
  try {
    await openNaming(ip);
    // The address is recognized as e2e-roamer, which lists the MAC already: nothing to choose, and its name is there.
    await expect(page.getByLabel('Name', { exact: true })).toHaveValue('e2e-roamer');
    await expect(page.getByTestId('recognize-by')).toHaveCount(0);
    await expect(page.getByTestId('mac-only-limits')).toHaveCount(0);
    const put = page.waitForRequest((r) => r.method() === 'PUT' && r.url().endsWith('/api/v1/clients/e2e-roamer') && !r.url().includes('dryRun'));
    await page.getByRole('button', { name: 'Save' }).click();
    // The same device, with its keys as they were (the MAC alone), not a second device for the address.
    expect((await put).postDataJSON().match).toEqual([mac]);
    await expect(page.getByRole('status').filter({ hasText: 'Saved.' })).toBeVisible();
    const items = (await (await page.request.get('/api/v1/clients')).json()).items as { name: string; match: string[] }[];
    expect(items.filter((c) => c.match.includes(ip))).toEqual([]);
    expect(items.find((c) => c.name === 'e2e-roamer')?.match).toEqual([mac]);
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
    await removeDevice('e2e-roamer');
  }
});

test('api_010 a MAC only this node sees is offered, not chosen', async () => {
  const ip = '127.0.0.93';
  const mac = '00:11:22:33:44:93';
  await recognizeAs(ip, { identifiedBy: 'default', mac, macFrom: 'neighbor' });
  try {
    await openNaming(ip);
    const by = page.getByTestId('recognize-by');
    // Other servers in a cluster, a pod or Docker don't see this MAC: the address is what the form starts with, and says why.
    await expect(by.getByRole('radio', { name: /This address/ })).toBeChecked();
    await expect(by.getByRole('radio', { name: /Its MAC address/ })).not.toBeChecked();
    await expect(by).toContainText(`Its MAC address, ${mac} (seen on this network): follows the device when its address changes, while this server's neighbor table still holds this MAC at one address`);
    await expect(page.getByTestId('mac-reason')).toContainText(
      "Only this server sees this MAC address directly: other servers in your cluster, or one in Docker or Kubernetes, won't recognize the device by it.",
    );
    await expect(page.getByTestId('mac-randomized')).toHaveCount(0);
    await expect(page.getByTestId('mac-only-limits')).toHaveCount(0);
    // Choosing it anyway is allowed, and says what it leaves out; going back takes that away.
    await by.getByRole('radio', { name: /Its MAC address/ }).check();
    await expect(page.getByTestId('mac-only-limits')).toBeVisible();
    await by.getByRole('radio', { name: /This address/ }).check();
    await expect(page.getByTestId('mac-only-limits')).toHaveCount(0);
    await page.getByLabel('Name', { exact: true }).fill('e2e-neighbor');
    const put = page.waitForRequest((r) => r.method() === 'PUT' && r.url().endsWith('/api/v1/clients/e2e-neighbor') && !r.url().includes('dryRun'));
    await page.getByRole('button', { name: 'Save' }).click();
    expect((await put).postDataJSON().match).toEqual([ip]);
    await expect(page.getByRole('status').filter({ hasText: 'Saved.' })).toBeVisible();
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
    await removeDevice('e2e-neighbor');
  }
});

test('api_010 a shared or private MAC is flagged', async () => {
  const ip = '127.0.0.94';
  const mac = '02:00:00:00:00:94';
  await recognizeAs(ip, { identifiedBy: 'default', mac, macFrom: 'router', macShared: true, macRandomized: true });
  try {
    await openNaming(ip);
    const by = page.getByTestId('recognize-by');
    // A MAC the router reports at more than one address (a range extender) is never the default.
    await expect(by.getByRole('radio', { name: /This address/ })).toBeChecked();
    await expect(page.getByTestId('mac-reason')).toContainText(
      "Your router reports this MAC address at more than one address (a range extender or bridge may share it), so it can't tell these devices apart.",
    );
    // The notice about a private address belongs to the MAC, so it shows once the MAC is chosen.
    await expect(page.getByTestId('mac-randomized')).toHaveCount(0);
    await by.getByRole('radio', { name: /Its MAC address/ }).check();
    await expect(page.getByTestId('mac-randomized')).toContainText(
      'It stays the same on your network unless the device is set to change it or forgets the network; if it changes, name the device again, or turn its private address off for this network.',
    );
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
  }
});

// REQ: API-010, FLT-006 (ADR-183) — fix round 2. An existing device keeps its keys by default.
test('api_010 an address-named device keeps its keys unless the MAC is chosen', async () => {
  const ip = '127.0.0.95';
  const mac = '02:00:00:00:00:95';
  const csrf = await csrfToken();
  const made = await page.request.put('/api/v1/clients/e2e-ipdev', { headers: { 'x-csrf-token': csrf }, data: { match: [ip], groups: ['default'] } });
  expect(made.status()).toBe(200);
  await recognizeAs(ip, { device: 'e2e-ipdev', identifiedBy: 'ip', mac, macFrom: 'router' });
  const savedAs = async () => {
    const put = page.waitForRequest((r) => r.method() === 'PUT' && r.url().endsWith('/api/v1/clients/e2e-ipdev') && !r.url().includes('dryRun'));
    await page.getByRole('button', { name: 'Save' }).click();
    const match = (await put).postDataJSON().match as string[];
    await expect(page.getByRole('status').filter({ hasText: 'Saved.' })).toBeVisible();
    await page.keyboard.press('Escape');
    return match;
  };
  try {
    // The router's MAC is offered, not preselected: the device recognized by its address keeps its keys.
    await openNaming(ip);
    const by = page.getByTestId('recognize-by');
    await expect(by).toBeVisible();
    await expect(page.getByLabel('Name', { exact: true })).toHaveValue('e2e-ipdev');
    await expect(by.getByRole('radio', { name: /This address/ })).toBeChecked();
    await expect(by.getByRole('radio', { name: /Its MAC address/ })).not.toBeChecked();
    await expect(page.getByTestId('mac-only-limits')).toHaveCount(0);
    expect(await savedAs()).toEqual([ip]);
    // Choosing the MAC replaces the address key, and says what that leaves out.
    await openNaming(ip);
    await page.getByTestId('recognize-by').getByRole('radio', { name: /Its MAC address/ }).check();
    await expect(page.getByTestId('mac-only-limits')).toBeVisible();
    expect(await savedAs()).toEqual([mac]);
    expect((await deviceNow('e2e-ipdev'))?.match).toEqual([mac]);
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
    await removeDevice('e2e-ipdev');
  }
});

// REQ: API-010, FLT-006 (ADR-183) — a MAC the neighbor table holds at two addresses (a MAC-translating
// extender) is flagged as the router's shared one is, with words about this server's table.
test('api_010 a MAC the neighbor table holds at two addresses is flagged', async () => {
  const ip = '127.0.0.96';
  const mac = '00:11:22:33:44:96';
  await recognizeAs(ip, { identifiedBy: 'default', mac, macFrom: 'neighbor', macShared: true });
  try {
    await openNaming(ip);
    const by = page.getByTestId('recognize-by');
    await expect(by.getByRole('radio', { name: /This address/ })).toBeChecked();
    await expect(page.getByTestId('mac-reason')).toContainText(
      "This server's neighbor table holds this MAC address at more than one address (a range extender or bridge may share it), so it can't tell these devices apart.",
    );
    await expect(page.getByTestId('mac-reason')).not.toContainText('Your router');
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute(`**/api/v1/clients/${ip}/identity`);
  }
});

// REQ: API-010, FLT-006 (ADR-183) — a MAC is read in every spelling the server reads (`MatchKey::parse`):
// either separator, mixed, any case, with the stray `+` the parser lets by, and compared as bytes.
test('api_010 a MAC key is read in every spelling the server reads', () => {
  expect(normMac('AA-BB-CC-DD-EE-01')).toBe('aa:bb:cc:dd:ee:01');
  expect(normMac(' aa:bb-cc:dd-ee:01 ')).toBe('aa:bb:cc:dd:ee:01');
  expect(normMac('+f:ab:cd:ef:01:02')).toBe('0f:ab:cd:ef:01:02');
  for (const ok of ['aa:bb:cc:dd:ee:01', 'AA-BB-CC-DD-EE-01', 'aa:bb-cc:dd-ee:01', '+f:ab:cd:ef:01:02']) expect(isMac(ok), ok).toBe(true);
  for (const no of ['aa:bb:cc:dd:ee', 'aa:bb:cc:dd:ee:0', 'aa:bb:cc:dd:ee:01:02', '192.168.1.5', 'id:kids', 'gg:bb:cc:dd:ee:01', '++:bb:cc:dd:ee:01']) expect(isMac(no), no).toBe(false);
  expect(listsMac(['192.168.1.5', 'AA-BB-CC-DD-EE-01'], 'aa:bb:cc:dd:ee:01')).toBe(true);
  expect(listsMac(['+f:ab:cd:ef:01:02'], '0f:ab:cd:ef:01:02')).toBe(true);
  expect(listsMac(['aa:bb:cc:dd:ee:02'], 'aa:bb:cc:dd:ee:01')).toBe(false);
  expect(sameIp('192.168.1.5/32', '192.168.1.5')).toBe(true);
  expect(sameIp('::ffff:192.168.1.5', '192.168.1.5')).toBe(true);
  expect(sameIp('192.168.1.0/24', '192.168.1.5')).toBe(false);
});

// REQ: FLT-013, FLT-006 (ADR-183) — Explain's words say where a MAC comes from, and no more than that:
// "from your router" only for this node's router, "from another server in your cluster" for a member's,
// "seen on this network" only for the neighbor table, "given with the question" for the caller's own.
test('flt_013 explain says where the MAC that identified the client comes from', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const cases: { by: string; from: string | undefined; by_text: string; from_text: string | null }[] = [
    { by: 'router_mac', from: 'router', by_text: '(by its MAC address, from your router)', from_text: '(from your router)' },
    { by: 'router_mac', from: 'peer', by_text: '(by its MAC address, from another server in your cluster)', from_text: '(from another server in your cluster)' },
    { by: 'neighbor_mac', from: 'neighbor', by_text: '(by its MAC address, seen on this network)', from_text: '(seen on this network)' },
    { by: 'neighbor_mac', from: 'given', by_text: '(by its MAC address, given with the question)', from_text: '(given with the question)' },
  ];
  for (const c of cases) {
    await page.route('**/api/v1/explain**', async (route) => {
      const real = await route.fetch();
      const body = await real.json();
      body.client = { ...body.client, mac: '02:00:00:00:00:97', macFrom: c.from, device: 'e2e-tablet', identifiedBy: c.by };
      await route.fulfill({ json: body });
    });
    try {
      await page.goto('/#/');
      await page.goto('/#/explain?name=nas.e2e.test&client=127.0.0.1');
      await expect(page.getByTestId('explain-identified-by')).toHaveText(c.by_text);
      await expect(page.getByTestId('explain-mac-from')).toHaveText(c.from_text as string);
    } finally {
      await page.unroute('**/api/v1/explain**');
    }
  }
});

// REQ: OBS-001, API-010 (ADR-218) — Clients > Last hour shows a device recognized by client ID by its
// name with a "client ID" tag: no menu, so no "Name this device" (it is named in the configuration,
// and its row has no address); no Queries or Day links (the query log keeps the addresses its
// queries came from); its When and Rhythm links use its name. An address row keeps its menu.
test('obs_001 a device recognized by client ID on Clients, last hour', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.route('**/api/v1/stats/top?**', (route) => {
    const u = route.request().url();
    if (!u.includes('kind=clients') || !u.includes('hour=rolling')) return route.fallback();
    return route.fulfill({
      json: {
        missingNodes: [],
        items: [
          { key: 'e2e-phone', name: 'e2e-phone', count: 12, errorBound: 0, groups: ['default'], byClientId: true },
          { key: '127.0.0.1', count: 3, errorBound: 0, groups: ['default'] },
        ],
      },
    });
  });
  try {
    await page.goto('/#/');
    await page.goto('/#/clients?tab=seen');
    const chip = page.getByTestId('client-id-chip');
    await expect(chip).toHaveCount(1);
    await expect(chip).toContainText('e2e-phone');
    await expect(chip).toContainText('client ID');
    const row = page.getByRole('row').filter({ has: chip });
    await expect(row.getByRole('button', { name: 'e2e-phone' })).toHaveCount(0);
    await expect(row.getByRole('menuitem')).toHaveCount(0);
    await expect(row.getByRole('link', { name: 'Queries' })).toHaveCount(0);
    await expect(row.getByTestId('open-timeline')).toHaveCount(0);
    await expect(row.getByRole('link', { name: 'When' })).toHaveAttribute('href', /key=e2e-phone/);
    await expect(row.getByTestId('open-rhythm')).toBeVisible();
    const other = page.getByRole('row').filter({ hasText: '127.0.0.1' }).first();
    await expect(other.getByRole('link', { name: 'Queries' })).toBeVisible();
    await other.getByRole('button', { name: '127.0.0.1' }).first().click();
    await expect(other.getByRole('menuitem', { name: /Name this device/ })).toBeVisible();
    await page.keyboard.press('Escape');
  } finally {
    await page.unroute('**/api/v1/stats/top?**');
  }
});

// ---- REQ: OBS-001, API-010, FLT-005 (ADR-231, GitHub issue #133) — the query log's rows name a device
// recognized by client ID (`byClientId`: its name, the tag and the address it came from beside it),
// and the Why? drawer of such a row has no explanation (it would be of the proxy's address) but a
// quick rule form that names the device and warns about a shared address.

/** A row of a device recognized by client ID behind a proxy at 10.77.0.1, as the API sends it. */
const ID_ROW = {
  time: '2026-12-01T12:00:00.000Z',
  tsUnixMicros: 1_796_000_000_000_000,
  client: '10.77.0.1',
  clientName: 'e2e-idphone',
  byClientId: true,
  group: 'lab',
  name: 'by-id.e2e.test',
  qtype: 'A',
  status: 'forwarded',
  rcode: 'NOERROR',
  proto: 'doh',
  totalMs: 2,
  upstreamMs: 1,
  responseBytes: 40,
  answers: 1,
};
const idPage = (items: object[]) => ({ items, scanned: { segments: 1, blocksRead: 1, blocksTotal: 1, rowsScanned: 3 }, missingNodes: [] });

test('obs_001 a device recognized by client ID on the query log', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.route('**/api/v1/queries?**', (route) =>
    route.fulfill({
      json: idPage([
        ID_ROW,
        { ...ID_ROW, tsUnixMicros: ID_ROW.tsUnixMicros - 1, client: '10.77.0.2', clientName: 'router-named', byClientId: undefined, name: 'named.e2e.test' },
        { ...ID_ROW, tsUnixMicros: ID_ROW.tsUnixMicros - 2, client: '10.77.0.3', clientName: undefined, byClientId: undefined, name: 'plain.e2e.test' },
      ]),
    }),
  );
  try {
    await page.goto('/#/');
    await page.goto('/#/queries');
    const chip = page.getByTestId('client-id-chip');
    await expect(chip).toHaveCount(1);
    await expect(chip).toContainText('e2e-idphone');
    await expect(chip).toContainText('client ID');
    const row = page.getByRole('row').filter({ has: chip });
    // The address it came from is on the page, as text, not only in a tooltip.
    await expect(row.getByTestId('client-address')).toHaveText('10.77.0.1');
    await expect(row.getByRole('button', { name: 'e2e-idphone' })).toHaveCount(0);
    await expect(row.getByRole('menuitem')).toHaveCount(0);
    // The other rows keep their menu, and show no second address.
    const named = page.getByRole('row').filter({ hasText: 'named.e2e.test' });
    await expect(named.getByRole('button', { name: 'router-named' })).toBeVisible();
    await expect(named.getByTestId('client-address')).toHaveCount(0);
    const plain = page.getByRole('row').filter({ hasText: 'plain.e2e.test' });
    await expect(plain.getByRole('button', { name: '10.77.0.3' })).toBeVisible();
  } finally {
    await page.unroute('**/api/v1/queries?**');
  }
});

/** The Why? drawer of the client ID row is open on `p`; the explanation and identity reads are counted. */
async function idDrawer(p: Page) {
  const asked: string[] = [];
  p.on('request', (r) => {
    const path = new URL(r.url()).pathname;
    if (path === '/api/v1/explain' || path.endsWith('/identity')) asked.push(path);
  });
  await p.route('**/api/v1/queries?**', (route) => route.fulfill({ json: idPage([ID_ROW]) }));
  await p.goto('http://127.0.0.1:18054/#/queries');
  await p.getByRole('button', { name: 'Explain & rule' }).first().click();
  return asked;
}

test('flt_005 the Why drawer of a client ID row has no explanation and a quick rule for the device', async () => {
  const csrf = await csrfToken();
  await removeRules();
  const put = await page.request.put('/api/v1/clients/e2e-idphone', { headers: { 'x-csrf-token': csrf }, data: { match: ['id:e2e-idphone-1'], groups: ['lab'] } });
  expect(put.status()).toBe(200);
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  try {
    const asked = await idDrawer(page);
    const form = page.getByTestId('quick-rule-form');
    await expect(form).toBeVisible();
    // One sentence in place of the explanation: why, and where the query came from.
    await expect(page.getByTestId('why-client-id')).toContainText('e2e-idphone has a client ID');
    await expect(page.getByTestId('why-client-id')).toContainText('10.77.0.1');
    await expect(page.getByTestId('why-client-id')).not.toContainText('recognized by the client ID');
    await expect(page.getByText('Explains how this query would be handled now')).toHaveCount(0);
    // The rule is for the device, by name, never for the proxy's address.
    await expect(deviceField(form)).toHaveValue('e2e-idphone');
    await expect(form.getByRole('combobox', { name: 'Applies to' })).toHaveValue('device');
    await expect(form.getByTestId('quick-rule-shared-address')).toHaveCount(0);
    await expect(whySeen(form)).toContainText('This query is shown as e2e-idphone, which has a client ID');
    await expect(whySeen(form)).toContainText('10.77.0.1');
    await expect(whySeen(form)).not.toContainText('is your device');
    // A rule for a device recognized by client ID isn't tried on the log's addresses: one line says so, and no card shows "no change".
    await expect(form.getByTestId('quick-rule-not-simulated')).toBeVisible();
    await expect(form.getByTestId('simulation')).toHaveCount(0);
    await form.getByRole('button', { name: 'Block' }).click();
    await form.getByRole('button', { name: 'Save rule' }).click();
    await expect(form.getByTestId('quick-rule-saved')).toBeVisible();
    const devices = (await rulesNow()).map((r) => r.devices);
    expect(devices).toEqual([['e2e-idphone']]);
    expect(JSON.stringify(devices)).not.toContain('10.77.0.1');
    await page.waitForTimeout(500); // a read the drawer would still make has been made by now
    expect(asked, 'neither the explanation nor the identity of the proxy address was asked for').toEqual([]);
  } finally {
    await page.unroute('**/api/v1/queries?**');
    await removeRules();
    await page.request.delete('/api/v1/clients/e2e-idphone', { headers: { 'x-csrf-token': csrf } });
  }
});

test('flt_005 the quick rule form warns when its device is a shared address', async () => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/#/');
  try {
    await idDrawer(page);
    const form = page.getByTestId('quick-rule-form');
    const warning = form.getByTestId('quick-rule-shared-address');
    await expect(form).toBeVisible();
    await expect(warning).toHaveCount(0);
    // The proxy's address as the device: every device behind it is meant.
    await deviceField(form).fill('10.77.0.1');
    await expect(warning).toBeVisible();
    await expect(warning).toContainText('10.77.0.1');
    await expect(warning).toContainText('every query from it');
    await expect(warning).toContainText('may be where several devices connect from');
    // For the address, the rule is tried on the log's addresses; for the device's name it isn't.
    await expect(form.getByTestId('simulation')).toBeVisible();
    await expect(form.getByTestId('quick-rule-not-simulated')).toHaveCount(0);
    // The same address written as a host network or as an IPv4-mapped one warns too.
    for (const same of ['10.77.0.1/32', '::ffff:10.77.0.1']) {
      await deviceField(form).fill(same);
      await expect(warning, same).toBeVisible();
    }
    // The name again: no warning. A group or everyone: none either.
    await deviceField(form).fill('e2e-idphone');
    await expect(warning).toHaveCount(0);
    await expect(form.getByTestId('quick-rule-not-simulated')).toBeVisible();
    await deviceField(form).fill('10.77.0.1');
    await expect(warning).toBeVisible();
    await form.getByRole('combobox', { name: 'Applies to' }).selectOption('group');
    await expect(warning).toHaveCount(0);
    await form.getByRole('combobox', { name: 'Applies to' }).selectOption('everyone');
    await expect(warning).toHaveCount(0);
  } finally {
    await page.unroute('**/api/v1/queries?**');
  }
});

test('flt_005 a viewer sees no quick rule form on the Why drawer of a client ID row', async ({ browser }) => {
  const ctx = await browser.newContext();
  const vp = await ctx.newPage();
  try {
    await vp.goto('http://127.0.0.1:18054/');
    await vp.getByLabel('Username', { exact: true }).fill(VIEWER.user);
    await vp.getByLabel('Password', { exact: true }).fill(VIEWER.pass);
    await vp.getByRole('button', { name: 'Sign in' }).click();
    await expect(vp.getByRole('heading', { name: 'Dashboard' })).toBeVisible({ timeout: 30_000 });
    const asked = await idDrawer(vp);
    await expect(vp.getByTestId('why-client-id')).toBeVisible();
    await expect(vp.getByTestId('quick-rule-form')).toHaveCount(0);
    await vp.waitForTimeout(500);
    expect(asked, 'a viewer is asked for neither').toEqual([]);
  } finally {
    await ctx.close();
  }
});

// REQ: FLT-005 (ADR-245, GitHub issue #151) — one-click Allow on a blocked query log row creates a
// global allow rule with inline confirmation and one-click Undo.
test('flt_005 one-click Allow and Undo on a blocked query log row', async () => {
  await removeRules();
  // Leave /queries first so the drawer left open by the preceding client-ID test unmounts.
  await page.goto('/#/');
  await page.goto('/#/queries?status=blocked&name=ads.e2e.test&match=exact');
  const allowBtn = page.getByTestId('quick-allow').first();
  await expect(allowBtn).toBeVisible();
  await allowBtn.click();
  await expect(page.getByTestId('quick-allowed').first()).toBeVisible();
  const notice = page.getByTestId('quick-allow-notice');
  await expect(notice).toBeVisible();
  expect((await rulesNow()).some((r) => r.action === 'allow' && r.devices.length === 0 && r.groups.length === 0)).toBe(true);
  await notice.getByRole('button', { name: 'Undo' }).click();
  await expect(notice).toBeHidden();
  expect(await rulesNow()).toEqual([]);
});

// REQ: OBS-003 (ADR-244, GitHub issue #161) — multi-day query log shows day separators, respects
// the chosen display timezone, and displays the winning upstream.
test('obs_003 query log day separators, timezone selector, and winning upstream', async () => {
  await page.route('**/api/v1/queries?*', (route) =>
    route.fulfill({
      json: {
        items: [
          {
            time: '2026-12-06T23:30:00.123Z',
            tsUnixMicros: 1796599800123000,
            client: '192.168.1.20',
            name: 'example.com',
            qtype: 'A',
            status: 'forwarded',
            rcode: 'NOERROR',
            proto: 'udp',
            upstream: 'quad9',
            totalMs: 12.3,
            upstreamMs: 11.8,
            responseBytes: 64,
            answers: 1,
          },
          {
            time: '2026-12-05T10:15:00.456Z',
            tsUnixMicros: 1796465700456000,
            client: '192.168.1.20',
            name: 'example.org',
            qtype: 'A',
            status: 'forwarded',
            rcode: 'NOERROR',
            proto: 'udp',
            upstream: 'cloudflare',
            totalMs: 8.1,
            upstreamMs: 7.5,
            responseBytes: 64,
            answers: 1,
          },
        ],
        scanned: { segments: 1, blocksRead: 1, blocksTotal: 1, rowsScanned: 2 },
      },
    }),
  );
  try {
    await page.goto('/#/queries');
    await expect(page.getByTestId('day-sep')).toHaveCount(2);
    await expect(page.getByTestId('row-upstream').first()).toHaveText('quad9');
    await page.getByTestId('qlog-tz').selectOption('UTC');
    await expect(page.locator('table.log tbody tr:not(.day-sep)').first()).toContainText('23:30:00.123');
    await page.getByTestId('qlog-tz').selectOption('Europe/Amsterdam');
    // 23:30 UTC in December is 00:30 CET the next day.
    await expect(page.locator('table.log tbody tr:not(.day-sep)').first()).toContainText('00:30:00.123');
    await page.getByTestId('qlog-tz').selectOption('');
  } finally {
    await page.unroute('**/api/v1/queries?*');
  }
});

// REQ: DNS-006, FLT-013, API-005 (ADR-246, GitHub issue #152) — Explain shows decoded local/cached
// answer records, Cache lookup shows decoded cached records, and tables sort by column headers.
test('dns_006 answer records in Explain and Cache lookup, and sortable table columns', async () => {
  // Explain on the local record shows its A record directly.
  await page.goto('/#/explain?name=nas.e2e.test&client=127.0.0.1');
  await expect(page.getByTestId('explain-records')).toBeVisible();
  await expect(page.getByTestId('explain-records')).toContainText('192.168.1.10');

  // Cache lookup renders decoded answer records when present.
  await page.route('**/api/v1/cache/lookup?*', (route) =>
    route.fulfill({
      json: {
        name: 'www.example.com',
        entries: [
          {
            node: null,
            qtype: 'A',
            rcode: 'NOERROR',
            answers: 2,
            authentic: false,
            dnssecOk: false,
            checkingDisabled: false,
            ttlLeftSeconds: 120,
            ageSeconds: 30,
            bytes: 128,
            hits: 5,
            records: [
              { name: 'www.example.com', rtype: 'CNAME', ttl: 120, value: 'cdn.example.net' },
              { name: 'cdn.example.net', rtype: 'A', ttl: 120, value: '93.184.216.34' },
            ],
          },
        ],
      },
    }),
  );
  try {
    await page.goto('/#/cache');
    const card = page.getByTestId('cache-card');
    await card.locator('form input').fill('www.example.com');
    await card.locator('form button').click();
    const recs = page.getByTestId('cache-records');
    await expect(recs).toBeVisible();
    await expect(recs).toContainText('cdn.example.net');
    await expect(recs).toContainText('93.184.216.34');
  } finally {
    await page.unroute('**/api/v1/cache/lookup?*');
  }

  // Sortable columns toggle aria-sort ascending/descending on Lists.
  await page.goto('/#/lists');
  const listHeader = page.locator('table th', { hasText: 'List' }).first();
  await expect(listHeader).toHaveAttribute('aria-sort', 'none');
  await listHeader.getByRole('button').click();
  await expect(listHeader).toHaveAttribute('aria-sort', 'ascending');
  await listHeader.getByRole('button').click();
  await expect(listHeader).toHaveAttribute('aria-sort', 'descending');
});
