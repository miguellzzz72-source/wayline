// REQ: OBS-040, OBS-045 (ADR-225) — the load rule of the Service health page, counted in a browser: over 5 simulated minutes with the
// tab visible the page asks at most 11 times and every address is exactly `?range=6h`; a hidden tab asks for nothing, and showing it
// asks once; twenty clicks across the four range buttons in two seconds ask at most once for each range; leaving the page ends
// the asking; and no request carries a cache header of its own. (The rule's logic, with a fake clock and no browser, is in
// 12-health-poll.spec.ts.) The overview is mocked and the clock is the page's own (`page.clock`). Expects the state 1-ui.spec.ts
// leaves (the admin), as 8-i18n-pages.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { failOnPageErrors } from './page-errors';
import { overview } from './health-fixtures';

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

type Seen = { url: string; range: string; headers: Record<string, string> }[];

/** What the n-th read gets: an overview of the range (nothing said), after a delay, never an answer, or a refusal. */
type Reply = { delay?: number; hang?: boolean; status?: number; json?: unknown };

async function mock(page: Page, reply: (n: number, range: string) => Reply = () => ({})): Promise<Seen> {
  const seen: Seen = [];
  await page.route('**/api/v1/health/overview**', async (route) => {
    const req = route.request();
    const range = new URL(req.url()).searchParams.get('range') ?? '';
    seen.push({ url: req.url(), range, headers: req.headers() });
    const r = reply(seen.length, range);
    if (r.hang) return new Promise<void>(() => undefined);
    if (r.delay) await new Promise((done) => setTimeout(done, r.delay));
    if (r.status) return route.fulfill({ status: r.status, contentType: 'application/problem+json', body: JSON.stringify(r.json) });
    return route.fulfill({ json: overview({ range: range as '1h' | '6h' | '24h' | '7d' }) });
  });
  return seen;
}

/** Opens the page under the page's own clock, paused a second on, so `runFor` moves it exactly. */
async function start(page: Page, reply?: (n: number, range: string) => Reply): Promise<Seen> {
  await page.clock.install();
  const seen = await mock(page, reply);
  await signIn(page);
  await page.goto('/#/health');
  await expect.poll(() => seen.length).toBe(1);
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
  await page.clock.pauseAt(Date.now() + 1000);
  return seen;
}

/** The page's own time moves 30 s, and the request that falls due (if any) is waited for. */
async function tick(page: Page, seen: Seen, expected: number) {
  await page.clock.runFor(30_000);
  await expect.poll(() => seen.length).toBe(expected);
}

test('obs_045 over five simulated minutes the page asks at most 11 times, each for exactly ?range=6h', async ({ page }) => {
  const seen = await start(page);
  for (let i = 2; i <= 11; i++) await tick(page, seen, i);
  expect(seen.length).toBeLessThanOrEqual(11);
  for (const s of seen) {
    const u = new URL(s.url);
    expect(u.pathname).toBe('/api/v1/health/overview');
    expect(u.search).toBe('?range=6h');
  }
});

test('obs_045 a hidden tab asks for nothing, and showing it asks once, not again until 30 s after', async ({ page }) => {
  // The tab's own visibility, as a test can set it: `visibilityState` and the `visibilitychange` event.
  await page.addInitScript(() => {
    let hidden = false;
    Object.defineProperty(Document.prototype, 'visibilityState', { configurable: true, get: () => (hidden ? 'hidden' : 'visible') });
    (window as unknown as { __hide: (h: boolean) => void }).__hide = (h) => {
      hidden = h;
      document.dispatchEvent(new Event('visibilitychange'));
    };
  });
  const seen = await start(page);
  const hide = (h: boolean) => page.evaluate((x) => (window as unknown as { __hide: (h: boolean) => void }).__hide(x), h);
  await hide(true);
  // Five minutes with the tab hidden: not one request.
  for (let i = 0; i < 10; i++) await page.clock.runFor(30_000);
  await page.waitForTimeout(300);
  expect(seen.length).toBe(1);
  // Shown: one request at once (a timer of 0 ms, which the paused clock fires when it moves), since the last start is long past.
  await hide(false);
  await page.clock.runFor(10);
  await expect.poll(() => seen.length).toBe(2);
  // Flipped every 2 s for two minutes (30 turns of 4 s): nothing until 30 s after that start, and then one every 30 s at most,
  // so four more at the most, none sooner.
  for (let i = 0; i < 30; i++) {
    await page.clock.runFor(2_000);
    await hide(true);
    await page.clock.runFor(2_000);
    await hide(false);
    await page.waitForTimeout(20);
  }
  await page.clock.runFor(10);
  await page.waitForTimeout(300);
  expect(seen.length).toBeLessThanOrEqual(2 + 4);
  expect(seen.length).toBeGreaterThanOrEqual(2 + 2);
});

test('obs_045 twenty clicks across the four ranges in two seconds ask at most once for each range', async ({ page }) => {
  const seen = await mock(page);
  await signIn(page);
  await page.goto('/#/health');
  await expect.poll(() => seen.length).toBe(1);
  const seg = page.getByRole('group', { name: 'Time range' });
  const names = ['1 h', '24 h', '7 d', '6 h'];
  const t0 = Date.now();
  for (let i = 0; i < 20; i++) await seg.getByRole('button', { name: names[i % 4], exact: true }).click();
  expect(Date.now() - t0, 'the clicks took about two seconds, not much more').toBeLessThan(20_000);
  await page.waitForTimeout(500);
  const per = new Map<string, number>();
  for (const s of seen) per.set(s.range, (per.get(s.range) ?? 0) + 1);
  for (const [range, n] of per) expect(n, range).toBe(1);
  expect(seen.length).toBeLessThanOrEqual(4);
  expect(seen[0].range).toBe('6h');
});

test('obs_045 leaving the page ends the asking', async ({ page }) => {
  const seen = await start(page);
  await tick(page, seen, 2);
  await page.goto('/#/');
  await expect(page.getByTestId('stat-queries')).toBeVisible();
  for (let i = 0; i < 6; i++) await page.clock.runFor(30_000);
  await page.waitForTimeout(300);
  expect(seen.length).toBe(2);
  // And coming back asks again, at once.
  await page.goto('/#/health');
  await expect.poll(() => seen.length).toBe(3);
});

test('obs_045 no request carries a cache header of its own, so the browser keeps the answer for the 10 s the server says', async ({ page }) => {
  const seen = await start(page);
  await tick(page, seen, 2);
  expect(seen.length).toBe(2);
  for (const s of seen) {
    for (const h of ['cache-control', 'pragma', 'if-none-match', 'if-modified-since']) expect(Object.keys(s.headers), `${h} on ${s.url}`).not.toContain(h);
    expect(s.headers['accept']).toContain('application/json');
  }
});

test('obs_045 a read that is never answered is given up at 30 s as a failure, and the page says it is stale after two', async ({ page }) => {
  const seen = await start(page, (n) => (n === 1 ? {} : { hang: true }));
  const asOf = page.getByTestId('mon-asof');
  await expect(asOf).toContainText('As of');
  // Read 2 starts at 30 s and is given up at 60 s (a failure); the next starts at once, no sooner than 30 s after it, and is given
  // up at 90 s (the second failure in a row).
  for (let i = 0; i < 3; i++) {
    await page.clock.runFor(30_000);
    await page.waitForTimeout(200);
  }
  await expect(asOf).toContainText('Stale since');
  expect(seen.length, 'a read every 30 s, none while one runs').toBeGreaterThanOrEqual(3);
  expect(seen.length).toBeLessThanOrEqual(4);
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
});

test('obs_045 a click made while a read runs is asked for as soon as that read ends', async ({ page }) => {
  const seen = await mock(page, (n) => (n === 1 ? { delay: 1200 } : {}));
  await signIn(page);
  await page.goto('/#/health');
  await expect.poll(() => seen.length).toBe(1);
  await page.getByRole('group', { name: 'Time range' }).getByRole('button', { name: '24 h', exact: true }).click();
  await expect.poll(() => seen.map((s) => s.range), { timeout: 10_000 }).toEqual(['6h', '24h']);
  await expect(page.getByRole('group', { name: 'Time range' }).getByRole('button', { name: '24 h', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByTestId('mon-nodes')).toBeVisible();
  await expect(page.getByTestId('mon-status')).toContainText('Healthy');
});

test('obs_045 clicking through the ranges for half a minute asks at most four times in any 10 s', async ({ page }) => {
  await page.addInitScript(() => {
    const asks: number[] = [];
    (window as unknown as { __asks: number[] }).__asks = asks;
    const original = window.fetch.bind(window);
    window.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input instanceof Request ? input.url : input).includes('/health/overview')) asks.push(performance.now());
      return original(input, init);
    };
  });
  await start(page);
  const seg = page.getByRole('group', { name: 'Time range' });
  const names = ['1 h', '24 h', '7 d', '6 h'];
  for (let i = 0; i < 100; i++) {
    await seg.getByRole('button', { name: names[i % 4], exact: true }).click();
    await page.clock.runFor(300);
  }
  await page.waitForTimeout(300);
  const asks = await page.evaluate(() => (window as unknown as { __asks: number[] }).__asks);
  let worst = 0;
  for (let i = 0; i < asks.length; i++) {
    let j = i;
    while (j < asks.length && asks[j] - asks[i] < 10_000) j++;
    worst = Math.max(worst, j - i);
  }
  expect(worst, 'asks in the busiest 10 s of the page clock').toBeLessThanOrEqual(4);
  expect(asks.length, 'each range was asked for').toBeGreaterThanOrEqual(4);
});

test('obs_045 a 401 on a read ends the asking, and the page follows the sign-out of the app', async ({ page }) => {
  const seen = await start(page, (n) => (n === 1 ? {} : { status: 401, json: { type: 'about:blank', title: 'Unauthorized', status: 401, code: 'unauthorized', detail: 'sign in again' } }));
  await page.clock.runFor(30_000);
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  await expect.poll(() => seen.length).toBe(2);
  for (let i = 0; i < 6; i++) await page.clock.runFor(30_000);
  await page.waitForTimeout(300);
  expect(seen.length, 'nothing asked after the sign-out').toBe(2);
});
