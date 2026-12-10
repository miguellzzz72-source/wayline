// REQ: API-004 (issue #193, ADR-263) — the sign-in page starts the one provider's sign-in itself when the operator turned
// `[auth.oidc] auto_start` on and no password form is offered: once, with the loop guards (a 10-minute mark of this tab
// that no answer about the user clears, a hold after a deliberate sign-out, storage that fails closed), a visible
// "Taking you to ..." state, and a page that waits for a click after a refusal, a return without a session or a Back.
// The test server has no provider and the option off, so each test gives its visitors the answer of `GET /auth/status`
// a server with them would give (made up for a signed-out visitor, the real one with the provider added for a signed-in
// one) and answers the start address itself: it counts every request to it. Sign-in sessions are the suite's admin's,
// made by the API in a context of the test's own (signing out ends that session only). The admin is created from the
// setup token when this file runs alone, as 9-devpack.spec.ts does.
import { expect, test, type Browser, type BrowserContext, type Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { NOTE_RESTORED, cachingBrowser, howShown, noCache, restoresPages } from './bfcache';
import { asAutoStart } from './oidc-auto';
import { failOnPageErrors, listen } from './page-errors';

test.describe.configure({ mode: 'serial' });
// A page error on any page a test opens fails the test (each visitor's page is listened to).
failOnPageErrors(test);

const UI = resolve(import.meta.dirname, '../..');
const ADMIN = { user: 'admin', pass: 'correct horse battery' };
const KC = { id: 'kc', name: 'Keycloak', autoStart: true };
const AK = { id: 'ak', name: 'Authentik', autoStart: true };
const HELD = 'wayline.signedOut';
const START = '**/api/v1/auth/oidc/*/start*';
const PROVIDER_PAGE = '<!doctype html><title>Provider</title><h1>Provider sign-in</h1>';
const REFUSAL = 'the sign-in provider said: access denied';
/** The note of a page where this tab started a sign-in by itself in the last 10 minutes: what happened, not why. */
const TRIED_NOTE = 'Automatic sign-in is paused because this tab started a sign-in by itself recently. Choose the button to sign in.';

test.beforeAll(async ({ browser }) => {
  const context = await browser.newContext({ baseURL: test.info().project.use.baseURL });
  const page = await context.newPage();
  await page.goto('/');
  const welcome = page.getByRole('heading', { name: 'Welcome to Wayline' });
  await expect(welcome.or(page.getByRole('heading', { name: 'Sign in', exact: true }))).toBeVisible();
  if (await welcome.isVisible()) {
    const token = readFileSync(join(UI, '.e2e/data/setup-token'), 'utf8').trim();
    await page.getByLabel('Setup token').fill(token);
    await page.getByLabel('Admin username').fill(ADMIN.user);
    await page.getByLabel('Password (at least 10 characters)').fill(ADMIN.pass);
    await page.getByLabel('Repeat password').fill(ADMIN.pass);
    await page.getByRole('button', { name: 'Create admin and sign in' }).click();
    await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
  }
  await context.close();
});

/** What the start address does: the provider's page, a refusal back to the sign-in page, a return to it with no session
 * (the callback that did not sign in), or an answer that leaves the page where it is (204: the browser does not leave, as
 * when Stop is pressed or a provider is slow, and a navigation in flight would stop the test's own waits), or the API's
 * own `429` (too many sign-ins in progress from this client), a JSON answer that is the whole page. */
type Start = 'provider' | 'refuse' | 'return' | 'stay' | 'busy';
type Answer = Record<string, unknown>;

/** The answer of `GET /auth/status` of a server with one provider, the option on, and no password form offered. */
const status = (over: Answer = {}): Answer => ({ setupRequired: false, authenticated: false, localLogin: false, passwordLoginRestricted: true, oidc: [KC], ...over });

type Visitor = {
  context: BrowserContext;
  page: Page;
  /** Every request to a start address, as its path and query. */
  hits: string[];
  ctl: { status: Answer | 'real'; start: Start };
};

/** A browser context with the status and the start address made up. `status: 'real'` passes the server's own answer
 * through with the provider added and the password form not offered (for a visitor with a real session). */
async function visitor(browser: Browser, o: { status?: Answer | 'real'; start?: Start; init?: () => void; listening?: boolean } = {}): Promise<Visitor> {
  const context = await browser.newContext({ baseURL: test.info().project.use.baseURL });
  if (o.init) await context.addInitScript(o.init);
  const hits: string[] = [];
  const ctl: Visitor['ctl'] = { status: o.status ?? status(), start: o.start ?? 'provider' };
  // A request answered into a page that is closing is no error of the test.
  const answer = (p: Promise<unknown>) => p.catch(() => undefined);
  await context.route('**/api/v1/auth/status', async (route) => {
    if (ctl.status !== 'real') return answer(route.fulfill({ json: ctl.status }));
    const res = await route.fetch();
    const body = await res.json();
    return answer(route.fulfill({ response: res, json: { ...body, localLogin: false, passwordLoginRestricted: true, oidc: [KC] } }));
  });
  await context.route(START, async (route) => {
    const u = new URL(route.request().url());
    hits.push(u.pathname + u.search);
    if (ctl.start === 'stay') return answer(route.fulfill({ status: 204 }));
    if (ctl.start === 'busy') {
      const problem = { type: 'about:blank', title: 'Too Many Requests', status: 429, code: 'too_many_requests', detail: 'too many sign-ins in progress from this address' };
      return answer(route.fulfill({ status: 429, headers: { 'retry-after': '30' }, json: problem }));
    }
    if (ctl.start === 'refuse') return answer(route.fulfill({ status: 302, headers: { location: `/#/?loginError=${encodeURIComponent(REFUSAL)}` } }));
    if (ctl.start === 'return') return answer(route.fulfill({ status: 302, headers: { location: '/#/' } }));
    return answer(route.fulfill({ status: 200, contentType: 'text/html', body: PROVIDER_PAGE }));
  });
  const page = await context.newPage();
  if (o.listening !== false) listen(page);
  return { context, page, hits, ctl };
}

/** A visitor with a session of its own (the admin's, made by the API): the real status, the provider added. */
async function signedIn(browser: Browser, o: { init?: () => void; listening?: boolean } = {}): Promise<Visitor> {
  const v = await visitor(browser, { status: 'real', init: o.init, listening: o.listening });
  const r = await v.context.request.post('/api/v1/auth/login', { data: { username: ADMIN.user, password: ADMIN.pass } });
  expect(r.ok(), 'the admin signs in by the API').toBe(true);
  return v;
}

const button = (p: Page) => p.getByRole('link', { name: /^Sign in with / });
const going = (p: Page) => p.getByTestId('autostart-going');
const paused = (p: Page) => p.getByTestId('autostart-paused');
const heldMark = (p: Page) => p.evaluate((k) => localStorage.getItem(k), HELD);

test('api_004 the sign-in page starts the one provider once and keeps the deep link', async ({ browser }) => {
  // While the browser is on its way (the start address leaves the page where it is for the five seconds before the page
  // gives up): the page says where it is going and offers nothing to click.
  const v = await visitor(browser, { start: 'stay' });
  await v.page.goto('/#/queries');
  await expect(going(v.page)).toHaveText('Taking you to Keycloak to sign in…');
  await expect(v.page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
  await expect(button(v.page)).toHaveCount(0);
  await expect(v.page.getByLabel('Username', { exact: true })).toHaveCount(0);
  await expect(v.page.getByText('Password sign-in is turned off on this server.')).toHaveCount(0);
  // The exact address: the existing start address, the deep link as `returnTo`, once.
  await expect.poll(() => v.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries']);
  await v.context.close();

  // Where the start address is answered by the provider's page, that is where the browser is, after one request.
  const reach = await visitor(browser);
  await reach.page.goto('/#/queries');
  await expect(reach.page).toHaveURL(/\/api\/v1\/auth\/oidc\/kc\/start/);
  await expect(reach.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(reach.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries']);
  await reach.context.close();

  // An id is encoded into the path, and the page's own start address is the only one it builds.
  const odd = await visitor(browser, { status: status({ oidc: [{ id: 'we ird', name: 'Odd', autoStart: true }] }) });
  await odd.page.goto('/');
  await expect(odd.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(odd.hits).toEqual(['/api/v1/auth/oidc/we%20ird/start?returnTo=%2F%23%2F']);
  await odd.context.close();
});

test('api_004 after a sign-out the sign-in page waits for a click, in this tab and in another', async ({ browser }) => {
  const v = await signedIn(browser);
  await v.page.goto('/#/queries');
  await expect(v.page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  await v.page.getByRole('button', { name: 'Sign out' }).click();
  await expect(button(v.page)).toBeVisible();
  await expect(going(v.page)).toHaveCount(0);
  await expect(paused(v.page)).toHaveCount(0);
  expect(await heldMark(v.page)).toBe('1');
  // A reload, and a second tab of the same browser: the same page, nothing started.
  await v.page.reload();
  await expect(button(v.page)).toBeVisible();
  const other = await v.context.newPage();
  listen(other);
  await other.goto('/#/');
  await expect(button(other)).toBeVisible();
  expect(v.hits, 'no automatic start after a sign-out').toEqual([]);
  // A click starts it (once) and is allowed.
  await button(other).click();
  await expect(other.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(v.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2F']);
  await v.context.close();
});

test('api_004 a sign-out that fails still holds the automatic start', async ({ browser }) => {
  // The failed call is an error of the page's own click handler (an unhandled rejection): this page is not listened to.
  const v = await signedIn(browser, { listening: false });
  await v.page.goto('/#/queries');
  await expect(v.page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  // The server cannot be reached for the sign-out: the page leaves anyway (its user is cleared) and waits for a click.
  await v.context.route('**/api/v1/auth/logout', (r) => r.abort());
  await v.page.getByRole('button', { name: 'Sign out' }).click();
  await expect(button(v.page)).toBeVisible();
  await expect(going(v.page)).toHaveCount(0);
  expect(await heldMark(v.page)).toBe('1');
  expect(v.hits).toEqual([]);
  await v.context.close();
});

test('api_004 a live sign-out in the API explorer also waits for a click', async ({ browser }) => {
  const v = await signedIn(browser);
  await v.page.goto('/#/settings?tab=tokens');
  await v.page.getByTestId('api-explorer-toggle').click();
  await expect(v.page.getByTestId('api-explorer')).toBeVisible();
  await v.page.getByTestId('explorer-search').fill('/api/v1/auth/logout');
  await v.page.getByTestId('explorer-op-POST-/api/v1/auth/logout').click();
  await v.page.getByTestId('explorer-send').click();
  await expect(v.page.getByTestId('explorer-confirm-live')).toBeVisible();
  await v.page.getByTestId('explorer-confirm-send').click();
  await expect(v.page.getByTestId('explorer-status')).toContainText('204');
  expect(await heldMark(v.page)).toBe('1');
  // The session is over on the server: the next page load is the sign-in page, and it waits for a click.
  await v.page.reload();
  await expect(button(v.page)).toBeVisible();
  await expect(going(v.page)).toHaveCount(0);
  expect(v.hits).toEqual([]);
  await v.context.close();
});

test('api_004 a session that ends starts the sign-in and returns to where the visitor was', async ({ browser }) => {
  const v = await signedIn(browser);
  await v.page.goto('/#/queries');
  await expect(v.page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  // The session ends (expired, or revoked elsewhere): the next call finds it gone.
  await v.context.clearCookies({ name: 'wayline_session' });
  await v.page.evaluate(() => (location.hash = '#/lists'));
  await expect(v.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(v.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Flists']);
  await v.context.close();
});

test('api_004 a refusal shows the reason and does not start again', async ({ browser }) => {
  const v = await visitor(browser, { start: 'refuse' });
  await v.page.goto('/#/queries');
  await expect(v.page.getByRole('alert').filter({ hasText: REFUSAL })).toBeVisible();
  await expect(paused(v.page)).toHaveText('Automatic sign-in is paused because the last try did not work.');
  await expect(button(v.page)).toBeVisible();
  await expect(going(v.page)).toHaveCount(0);
  expect(v.hits).toHaveLength(1);
  // A reload keeps the reason in the address, and starts nothing.
  await v.page.reload();
  await expect(paused(v.page)).toBeVisible();
  await expect(button(v.page)).toBeVisible();
  expect(v.hits).toHaveLength(1);
  // The button still works, and the deep link of the first try is not kept (the refusal's address has none).
  v.ctl.start = 'provider';
  await button(v.page).click();
  await expect(v.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(v.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries', '/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2F']);
  await v.context.close();
});

test('api_004 coming back without a session does not start a second time', async ({ browser }) => {
  // The callback "worked" and the cookie did not stick (blocked cookies, an address that is not the public one): the page is
  // the sign-in page again, with nobody signed in.
  const v = await visitor(browser, { start: 'return' });
  await v.page.goto('/#/queries');
  await expect(paused(v.page)).toHaveText(TRIED_NOTE);
  await expect(button(v.page)).toBeVisible();
  await v.page.reload();
  await expect(paused(v.page)).toBeVisible();
  await expect(button(v.page)).toBeVisible();
  expect(v.hits).toHaveLength(1);
  await v.context.close();
});

test('api_004 a status that says signed in while the API says no starts only once', async ({ browser }) => {
  // One name over several nodes that do not share sessions: this node says "signed in", the next call (another node)
  // says no, again after every return. The mark of the first start is not cleared by an answer that names a user.
  const me = { id: 1, username: 'admin', role: 'admin', totpEnabled: false, allowBasicApi: true, recoveryCodesLeft: 0, via: 'session' };
  const v = await visitor(browser, { status: status({ authenticated: true, user: me, csrfToken: 'x' }), start: 'return' });
  await v.context.route(
    (u) => u.pathname.startsWith('/api/v1/') && !u.pathname.startsWith('/api/v1/auth/'),
    (r) => r.fulfill({ status: 401, json: { type: 'about:blank', title: 'Unauthorized', status: 401, code: 'unauthorized', detail: 'the session is gone' } }),
  );
  await v.page.goto('/#/queries');
  await expect(paused(v.page)).toHaveText(TRIED_NOTE);
  await expect(button(v.page)).toBeVisible();
  await v.page.reload();
  await expect(paused(v.page)).toBeVisible();
  expect(v.hits, 'one automatic start, whatever the status said in between').toHaveLength(1);
  await v.context.close();
});

test('api_004 the page checks what the server says: two providers, a password form, a refusal, the off switch', async ({ browser }) => {
  type Case = { name: string; status: Answer; at: string; show: (p: Page) => Promise<void> };
  const buttons = async (p: Page) => {
    await expect(button(p).first()).toBeVisible();
    await expect(going(p)).toHaveCount(0);
  };
  const cases: Case[] = [
    { name: 'two providers', status: status({ oidc: [KC, AK] }), at: '/#/', show: async (p) => expect(button(p)).toHaveCount(2) },
    { name: 'a password form is offered', status: status({ localLogin: true }), at: '/#/', show: async (p) => expect(p.getByLabel('Username', { exact: true })).toBeVisible() },
    { name: 'the server does not send the hint', status: status({ oidc: [{ id: 'kc', name: 'Keycloak' }] }), at: '/#/', show: buttons },
    { name: 'the hint is false', status: status({ oidc: [{ ...KC, autoStart: false }] }), at: '/#/', show: buttons },
    { name: 'a refusal is in the address', status: status(), at: `/#/?loginError=${encodeURIComponent(REFUSAL)}`, show: buttons },
    { name: 'the off switch', status: status(), at: '/#/queries?autostart=off', show: buttons },
    { name: 'the off switch after another key', status: status(), at: '/#/queries?client=1.2.3.4&autostart=off', show: buttons },
  ];
  for (const c of cases) {
    const v = await visitor(browser, { status: c.status });
    await v.page.goto(c.at);
    await expect(v.page.getByRole('heading', { name: 'Sign in', exact: true }), c.name).toBeVisible();
    await c.show(v.page);
    expect(v.hits, c.name).toEqual([]);
    await v.context.close();
  }
  // The off switch is read each time, kept nowhere, and not carried through the provider.
  const off = await visitor(browser);
  await off.page.goto('/#/queries?autostart=off');
  await expect(button(off.page)).toHaveAttribute('href', '/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries');
  await expect(paused(off.page)).toHaveCount(0);
  await off.page.goto('/#/queries?client=1.2.3.4&autostart=off');
  await off.page.reload();
  await expect(button(off.page)).toHaveAttribute('href', '/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries%3Fclient%3D1.2.3.4');
  expect(await off.page.evaluate(() => JSON.stringify([...Object.entries(localStorage), ...Object.entries(sessionStorage)]))).not.toContain('autostart');
  // Without it, the same address starts: the page is read again as the address changes, and the switch is not there.
  await off.page.evaluate(() => (location.hash = '#/queries'));
  await expect(off.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  expect(off.hits).toEqual(['/api/v1/auth/oidc/kc/start?returnTo=%2F%23%2Fqueries']);
  await off.context.close();
});

test('api_004 first-run setup and the display link are never sent to the provider', async ({ browser }) => {
  const setup = await visitor(browser, { status: status({ setupRequired: true }) });
  await setup.page.goto('/');
  await expect(setup.page.getByRole('heading', { name: 'Welcome to Wayline' })).toBeVisible();
  expect(setup.hits).toEqual([]);
  await setup.context.close();
  const display = await visitor(browser);
  await display.context.route('**/api/v1/auth/display', (r) => r.fulfill({ status: 401, json: { type: 'about:blank', title: 'Unauthorized', status: 401, code: 'unauthorized', detail: 'this display code is used or has expired' } }));
  await display.page.goto('/#/display?code=abcd-efgh');
  await expect(display.page.getByTestId('display-error')).toBeVisible();
  expect(display.hits).toEqual([]);
  await display.context.close();
});

test('api_004 a browser that cannot keep its marks never starts by itself', async ({ browser }) => {
  // The init scripts run in the page: each is whole (no variable of this file reaches them).
  const blockedLocal = () =>
    Object.defineProperty(window, 'localStorage', {
      get() {
        throw new DOMException('blocked', 'SecurityError');
      },
    });
  const blockedSession = () =>
    Object.defineProperty(window, 'sessionStorage', {
      get() {
        throw new DOMException('blocked', 'SecurityError');
      },
    });
  const rejects = () => {
    // A storage that takes a write and keeps nothing (a full quota that does not throw).
    Storage.prototype.setItem = () => undefined;
  };
  const throws = () => {
    Storage.prototype.setItem = () => {
      throw new DOMException('quota', 'QuotaExceededError');
    };
  };
  for (const [name, init] of [
    ['the local storage is blocked', blockedLocal],
    ['the session storage is blocked', blockedSession],
    ['a write is dropped', rejects],
    ['a write throws', throws],
  ] as const) {
    const v = await visitor(browser, { init });
    await v.page.goto('/#/queries');
    await expect(button(v.page), name).toBeVisible();
    await expect(going(v.page), name).toHaveCount(0);
    expect(v.hits, name).toEqual([]);
    await v.context.close();
  }
  // A sign-out with the local storage blocked leaves nothing that could stop the next start, so nothing starts.
  const v = await signedIn(browser, { init: blockedLocal });
  await v.page.goto('/#/queries');
  await expect(v.page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  await v.page.getByRole('button', { name: 'Sign out' }).click();
  await expect(button(v.page)).toBeVisible();
  await v.page.reload();
  await expect(button(v.page)).toBeVisible();
  expect(v.hits, 'a sign-out with a blocked storage').toEqual([]);
  await v.context.close();
});

test('api_004 a page shown again from the back-forward cache waits for a click', async ({ browser }) => {
  // The browser may show this page again as it was when Back leaves the provider's page: no reload, so no new decision.
  // A pageshow with `persisted` is what it sends; the page then shows the button and says what happened.
  const v = await visitor(browser, { start: 'stay' });
  await v.page.goto('/#/queries');
  await expect(going(v.page)).toBeVisible();
  await expect.poll(() => v.hits.length).toBe(1);
  await v.page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true })));
  // At once (well before the page's own five seconds would have shown the button).
  await expect(going(v.page)).toHaveCount(0, { timeout: 2000 });
  await expect(paused(v.page)).toHaveText(TRIED_NOTE);
  await expect(button(v.page)).toBeVisible();
  // A pageshow of a page that is not from the cache changes nothing, and nothing starts again.
  await v.page.evaluate(() => window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: false })));
  await expect(button(v.page)).toBeVisible();
  expect(v.hits).toHaveLength(1);
  await v.context.close();
});

test('api_004 a page still here after five seconds shows the button', async ({ browser }) => {
  // Stop was pressed, or the provider (or this server asking it) is slow: the page is not left saying where it is going.
  const v = await visitor(browser, { start: 'stay' });
  await v.page.goto('/#/queries');
  await expect(going(v.page)).toBeVisible();
  await expect(going(v.page)).toHaveCount(0, { timeout: 15_000 });
  await expect(paused(v.page)).toBeVisible();
  await expect(button(v.page)).toBeVisible();
  expect(v.hits).toHaveLength(1);
  await v.context.close();
});

test('api_004 back from the provider after an automatic start waits for a click', async ({ browser }) => {
  // The real browser behaviour, where the browser has a back-forward cache (the suite's own Chromium turns it off): a session
  // ends on a page that was reached by a hash change, the page sends the browser to the provider (replacing that entry), and
  // Back lands on the page before it, shown again from the cache or loaded anew. Either way: the button, the note, no second
  // start. A browser that never shows a page again from the cache cannot say which, and the test skips, saying why.
  const { browser: own, note } = await cachingBrowser(test.info().project.use.launchOptions ?? {}, process.env.DVP_FULL_CHROME);
  try {
    const probeContext = await own.newContext({ baseURL: test.info().project.use.baseURL });
    await probeContext.addInitScript(NOTE_RESTORED);
    const probe = await restoresPages(await probeContext.newPage());
    console.log(`DVP_BFCACHE auto-start probe ${own.version()} ${note}${JSON.stringify(probe)}`);
    await probeContext.close();
    test.skip(!probe.restored, noCache(own, note, probe.why));
    const v = await signedIn(own, { init: NOTE_RESTORED });
    await v.page.goto('/#/');
    await expect(v.page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 20_000 });
    await v.page.evaluate(() => (location.hash = '#/queries'));
    await expect(v.page.getByRole('heading', { name: 'Query log' })).toBeVisible();
    await v.context.clearCookies({ name: 'wayline_session' });
    await v.page.evaluate(() => (location.hash = '#/lists'));
    await expect(v.page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
    expect(v.hits).toHaveLength(1);
    await v.page.goBack({ waitUntil: 'commit' });
    await expect(v.page).not.toHaveURL(/\/auth\/oidc\//);
    await expect(button(v.page)).toBeVisible();
    await expect(paused(v.page)).toBeVisible();
    await expect(going(v.page)).toHaveCount(0);
    console.log(`DVP_BFCACHE auto-start back ${own.version()} ${JSON.stringify(await howShown(v.page))}`);
    expect(v.hits, 'Back does not start it again').toHaveLength(1);
    await v.context.close();
  } finally {
    await own.close();
  }
});

test('api_004 a start address that answers 429 leaves the tab on that answer, and opening the address again shows the button', async ({ browser }) => {
  // What the docs say of a client that has all its sign-in places in use: the page is the API's JSON answer (the sign-in page
  // was replaced), a reload asks the start address again, and the web interface opened again in this tab, which has tried,
  // is the button and the note.
  const v = await visitor(browser, { start: 'busy' });
  await v.page.goto('/#/queries');
  await expect(v.page).toHaveURL(/\/api\/v1\/auth\/oidc\/kc\/start/);
  await expect(v.page.getByText('too many sign-ins in progress')).toBeVisible();
  expect(v.hits).toHaveLength(1);
  await v.page.reload();
  await expect(v.page.getByText('too many sign-ins in progress')).toBeVisible();
  expect(v.hits, 'a reload asks the start address again').toHaveLength(2);
  await v.page.goto('/#/queries');
  await expect(button(v.page)).toBeVisible();
  await expect(paused(v.page)).toHaveText(TRIED_NOTE);
  expect(v.hits, 'opening the web interface again starts nothing').toHaveLength(2);
  await v.context.close();
});

test('api_004 the status of the oidc job keeps the one provider of two, and every other field', async () => {
  // `3-oidc.spec.ts` makes its server (two providers, the option off) one with the option on by this function: what it
  // sends is what this runs. No browser.
  const two = {
    setupRequired: false,
    authenticated: true,
    user: { username: 'alice', role: 'admin' },
    csrfToken: 't',
    localLogin: true,
    passwordLoginRestricted: false,
    oidc: [
      { id: 'keycloak', name: 'Keycloak' },
      { id: 'authentik', name: 'Authentik' },
    ],
  };
  expect(asAutoStart(two, 'keycloak')).toEqual({ ...two, localLogin: false, passwordLoginRestricted: true, oidc: [{ id: 'keycloak', name: 'Keycloak', autoStart: true }] });
  expect(asAutoStart(two, 'authentik').oidc).toEqual([{ id: 'authentik', name: 'Authentik', autoStart: true }]);
  expect(asAutoStart(two, 'nobody').oidc).toEqual([]);
  expect(asAutoStart({ ...two, oidc: undefined }, 'keycloak').oidc).toEqual([]);
  expect(two.oidc[0], 'the server answer itself is not changed').not.toHaveProperty('autoStart');
});

test('api_004 the provider case of 3-oidc, step by step: an ended session goes to the provider and back, and a sign-out waits for a click', async ({ browser }) => {
  // The same steps as `3-oidc.spec.ts` ("an ended session goes to the provider and back to where it was, and a sign-out waits
  // for a click"), which only the oidc job can run because it needs a real Keycloak. Here the provider is made up: while it is
  // `signs-in` its start address signs the admin in by the API and returns to `returnTo` (what Keycloak does without a prompt
  // while it has a session of its own); the sign-out ends that session (`asks`: it shows its own page) and answers with a
  // provider sign-out address that returns to the web interface, as Keycloak's `post_logout_redirect_uri` does. The status is
  // the real server's answer with two providers added, and from step 3 rewritten by the `asAutoStart` the real case uses. The
  // marks of the browser are asserted after every step: `tried` (this tab, a time) and `held` (this browser, after a sign-out).
  const providers = [
    { id: 'keycloak', name: 'Keycloak' },
    { id: 'authentik', name: 'Authentik' },
  ];
  const context = await browser.newContext({ baseURL: test.info().project.use.baseURL });
  let optionOn = false;
  let provider: 'signs-in' | 'asks' = 'signs-in';
  const hits: string[] = [];
  await context.route('**/api/v1/auth/status', async (route) => {
    const res = await route.fetch();
    const body = { ...(await res.json()), oidc: providers };
    await route.fulfill({ response: res, json: optionOn ? asAutoStart(body, 'keycloak') : body });
  });
  await context.route(START, async (route) => {
    const u = new URL(route.request().url());
    hits.push(u.pathname + u.search);
    if (provider === 'asks') return route.fulfill({ status: 200, contentType: 'text/html', body: PROVIDER_PAGE });
    await context.request.post('/api/v1/auth/login', { data: { username: ADMIN.user, password: ADMIN.pass } });
    return route.fulfill({ status: 302, headers: { location: u.searchParams.get('returnTo') ?? '/' } });
  });
  await context.route('**/api/v1/auth/logout', async (route) => {
    const res = await route.fetch();
    provider = 'asks';
    await route.fulfill({ response: res, status: 200, json: { logoutUrl: '/?provider-logout=1' } });
  });
  const page = await context.newPage();
  listen(page);
  const marks = () => page.evaluate(() => ({ tried: sessionStorage.getItem('wayline.autoTried'), held: localStorage.getItem('wayline.signedOut') }));
  const KC_START = '/api/v1/auth/oidc/keycloak/start?returnTo=%2F%23%2Fqueries';

  // Step 1: the first visit, the option off (the server's two providers and the password form): nothing starts by itself.
  await page.goto('/#/queries');
  await expect(button(page)).toHaveCount(2);
  await expect(page.getByLabel('Username', { exact: true })).toBeVisible();
  await expect(going(page)).toHaveCount(0);
  expect(hits).toEqual([]);
  expect(await marks()).toEqual({ tried: null, held: null });

  // Step 2: the person clicks the provider's button and is back, signed in, on the page they asked for. A click is no
  // automatic start: neither mark is set.
  await button(page).filter({ hasText: 'Keycloak' }).click();
  await expect(page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('header .who')).toContainText(ADMIN.user);
  expect(hits).toEqual([KC_START]);
  expect(await marks()).toEqual({ tried: null, held: null });

  // Step 3: the option is on and the session here ends. The page that loads has no session, the status names one provider
  // with `autoStart` and no password form, the page starts the sign-in by itself, the provider (which has its own session)
  // returns without a prompt, and the person is back on the page they were on. `tried` is now a time; `held` is not set.
  optionOn = true;
  await context.clearCookies({ name: 'wayline_session' });
  await page.reload({ waitUntil: 'commit' });
  await expect(page.getByRole('heading', { name: 'Query log' })).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('header .who')).toContainText(ADMIN.user);
  expect(hits).toEqual([KC_START, KC_START]);
  const afterStart = await marks();
  expect(Number(afterStart.tried)).toBeGreaterThan(0);
  expect(afterStart.held).toBeNull();

  // Step 4: Sign out. `held` is written first; the provider's sign-out returns to the web interface, which loads with no
  // session and the status of step 3: exactly one button, no "Taking you to" line, no note, and no request to a start
  // address. `tried` is still the time of step 3 (a sign-in does not clear it), and `held` is set.
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page).toHaveURL(/provider-logout=1/);
  await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
  await expect(button(page)).toHaveCount(1);
  await expect(button(page)).toHaveText('Sign in with Keycloak');
  await expect(going(page)).toHaveCount(0);
  await expect(paused(page)).toHaveCount(0);
  expect(hits, 'no start address was asked for after the sign-out').toEqual([KC_START, KC_START]);
  const afterOut = await marks();
  expect(afterOut.tried).toBe(afterStart.tried);
  expect(afterOut.held).toBe('1');

  // Step 5: the button still works, and the provider (its session ended with the sign-out) shows its own page.
  await button(page).click();
  await expect(page.getByRole('heading', { name: 'Provider sign-in' })).toBeVisible();
  // (The page the provider returned to has no route in its address, so the click asks to come back to the start page.)
  expect(hits).toEqual([KC_START, KC_START, '/api/v1/auth/oidc/keycloak/start?returnTo=%2F%23%2F']);
  await context.close();
});
