// REQ: FLT-004, API-002 (ADR-206; GitHub issue #125) — Check now and Refresh now on the Lists page: an operator's buttons
// on each list's row, the answer under the row (what it means, the server's own error, the time and the node that ran it),
// a busy state while it runs, an API error through the page's error note, nothing for a viewer, and no sideways scroll at
// 360 px. The real server's lists are inline rules (no internet): their answers are the server's own; a failed download
// and a slow one are mocked. Expects the state 1-ui.spec.ts leaves (the admin), as 5-each-keys.spec.ts does.
import { expect, test, type Browser, type Page } from '@playwright/test';
import { failOnPageErrors, listen } from './page-errors';

failOnPageErrors(test);

const ADMIN = { user: 'admin', pass: 'correct horse battery' };
const VIEWER = { user: 'ln-viewer', pass: 'a viewer password for lists' };

async function signIn(page: Page, who = ADMIN) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(who.user);
  await page.getByLabel('Password', { exact: true }).fill(who.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

/** The row of list `name` in the lists table (the page's first card with a table: the editor below lists the entries too), and the answer row under it. */
const rowOf = (page: Page, name: string) =>
  page
    .locator('section.card')
    .filter({ has: page.locator('table') })
    .first()
    .locator('tbody tr')
    .filter({ has: page.locator('strong', { hasText: new RegExp(`^${name}$`) }) });
const answerOf = (page: Page, name: string) => rowOf(page, name).locator('xpath=following-sibling::tr[1][@data-testid="list-now-result"]');

/** A failed check, as a node whose list host is unreachable answers it. */
const failed = (list: string) => ({
  list, node: 'pi', op: 'check', ok: false, outcome: 'failed', detail: 'not downloaded', error: 'connect to 192.0.2.10:443: network is unreachable',
  elapsedMs: 3, warnings: [], enabled: true,
});

test('flt_004 an operator checks a list now: the answer under its row, from the server that ran it', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await signIn(page);
  await page.goto('/#/lists');
  const row = rowOf(page, 'e2e-block');
  await row.getByTestId('list-check-now').click();
  const notice = answerOf(page, 'e2e-block').getByTestId('list-now-notice');
  await expect(notice).toHaveClass(/\bok\b/);
  await expect(notice).toContainText('Works: 1 rule, the same as the stored copy.');
  await expect(answerOf(page, 'e2e-block').getByTestId('list-now-node')).toHaveText('home-dns');
  await expect(notice).toContainText(/In \d+ ms, on home-dns\./);
  // Refresh now of the same list right after its check: the stored inline rules are current.
  await row.getByTestId('list-refresh-now').click();
  await expect(notice).toContainText('Refreshed: the stored copy is current.');
  await expect(row.locator('td').nth(2)).toContainText('ok');
  // A second check within 10 s: the server's limit, through the page's error note.
  await row.getByTestId('list-check-now').click();
  await expect(answerOf(page, 'e2e-block')).toContainText('one check of a list every 10 s');
  await expect(answerOf(page, 'e2e-block').getByTestId('list-now-notice')).toHaveCount(0);
});

test('flt_004 a failed check shows the error as the server gave it, and the buttons wait while it runs', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  let release: () => void = () => {};
  const held = new Promise<void>((r) => (release = r));
  await page.route('**/api/v1/lists/e2e-block/check', async (r) => {
    await held;
    await r.fulfill({ json: failed('e2e-block') });
  });
  await signIn(page);
  await page.goto('/#/lists');
  const row = rowOf(page, 'e2e-block');
  await row.getByTestId('list-check-now').click();
  await expect(answerOf(page, 'e2e-block').getByTestId('list-now-busy')).toHaveText('Checking…');
  await expect(row.getByTestId('list-check-now')).toBeDisabled();
  await expect(row.getByTestId('list-refresh-now')).toBeDisabled();
  await expect(row.getByTestId('list-check-now')).toHaveAttribute('aria-busy', 'true');
  release();
  const notice = answerOf(page, 'e2e-block').getByTestId('list-now-notice');
  await expect(notice).toHaveClass(/\bbad\b/);
  await expect(notice).toContainText("Doesn't work:");
  await expect(answerOf(page, 'e2e-block').getByTestId('list-now-error')).toHaveText('connect to 192.0.2.10:443: network is unreachable');
  await expect(answerOf(page, 'e2e-block').getByTestId('list-now-node')).toHaveText('pi');
  await expect(row.getByTestId('list-check-now')).toBeEnabled();
});

async function viewerPage(browser: Browser, admin: Page): Promise<Page> {
  const csrf = (await (await admin.request.get('/api/v1/auth/status')).json()).csrfToken as string;
  const made = await admin.request.post('/api/v1/users', { headers: { 'x-csrf-token': csrf }, data: { username: VIEWER.user, password: VIEWER.pass, role: 'viewer' } });
  expect([200, 201, 409], await made.text()).toContain(made.status());
  const context = await browser.newContext({ baseURL: admin.url().split('/#')[0], viewport: { width: 1280, height: 900 }, locale: 'en-US' });
  const page = await context.newPage();
  listen(page);
  await signIn(page, VIEWER);
  return page;
}

test('flt_004 a viewer sees the lists without Check now or Refresh now', async ({ page, browser }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await signIn(page);
  await page.goto('/#/lists');
  await expect(rowOf(page, 'e2e-block').getByTestId('list-check-now')).toBeVisible();
  const viewer = await viewerPage(browser, page);
  await viewer.goto('/#/lists');
  await expect(rowOf(viewer, 'e2e-block')).toBeVisible();
  await expect(viewer.getByTestId('list-check-now')).toHaveCount(0);
  await expect(viewer.getByTestId('list-refresh-now')).toHaveCount(0);
  await viewer.context().close();
});

test('flt_004 at 360 px the buttons and a long answer stay inside the page', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 780 });
  const long = { ...failed('e2e-shadow'), error: `HTTP 404 Not Found from https://lists.example.org/${'very-long-path-segment/'.repeat(8)}hosts.txt` };
  await page.route('**/api/v1/lists/e2e-shadow/check', (r) => r.fulfill({ json: long }));
  await signIn(page);
  await page.goto('/#/lists');
  await rowOf(page, 'e2e-shadow').getByTestId('list-check-now').click();
  await expect(answerOf(page, 'e2e-shadow').getByTestId('list-now-error')).toContainText('very-long-path-segment');
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  expect(overflow, 'no sideways scroll of the page').toBeLessThanOrEqual(0);
});
