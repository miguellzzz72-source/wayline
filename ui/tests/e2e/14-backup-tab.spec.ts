// REQ: API-007 (T6.7) — backup and restore have a tab of their own in Settings: **Backup & restore**, an admin's, the last tab
// (after Cluster). The card with the download moved there from the System tab, which keeps the support package. A user who is
// not an admin has no such tab, and its address opens the first tab (as it does for Users). The test server is the real one;
// the operator and the viewer are real users made through the API in a browser context of their own, as 11-list-now.spec.ts
// does. Expects the admin 1-ui.spec.ts leaves; run alone, the first test's `beforeAll` makes it from the setup token, as
// 13-oidc-auto-start.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { failOnPageErrors, listen } from './page-errors';

failOnPageErrors(test);
test.use({ viewport: { width: 1280, height: 900 } });

const UI = resolve(import.meta.dirname, '../..');
const ADMIN = { user: 'admin', pass: 'correct horse battery' };
const BACKUP_TAB = 'Backup & restore';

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

async function signIn(page: Page, who = ADMIN) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(who.user);
  await page.getByLabel('Password', { exact: true }).fill(who.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

test('api_007 an admin finds Backup & restore as the last tab, after Cluster', async ({ page }) => {
  await signIn(page);
  await page.goto('/#/settings');
  await expect(page.getByRole('tab', { name: BACKUP_TAB })).toBeVisible();
  const names = (await page.getByRole('tablist', { name: 'Settings' }).getByRole('tab').allTextContents()).map((s) => s.trim());
  expect(names.slice(-2), `the tabs: ${names.join(', ')}`).toEqual(['Cluster', BACKUP_TAB]);
});

test('api_007 the Backup & restore tab holds the backup card, and its button downloads a backup', async ({ page }) => {
  await signIn(page);
  // The tab is in the address: a link, a reload and Back keep it.
  await page.goto('/#/settings?tab=backup');
  await page.reload();
  const tab = page.getByTestId('backup-tab');
  await expect(tab).toBeVisible();
  await expect(page.getByRole('tab', { name: BACKUP_TAB })).toHaveAttribute('aria-selected', 'true');
  await expect(tab.getByRole('heading', { name: 'Backup' })).toBeVisible();
  await expect(tab).toContainText('wayline backup restore FILE');
  await expect(tab).toContainText('wayline backup create --include-qlog');
  const link = tab.getByRole('link', { name: 'Download a backup' });
  await expect(link).toHaveAttribute('href', '/api/v1/backup');
  const [download] = await Promise.all([page.waitForEvent('download'), link.click()]);
  expect(download.suggestedFilename()).toMatch(/^wayline-.+\.ttbk$/);
  // Reached by the tab strip too, from the first tab.
  await page.goto('/#/settings');
  await page.getByRole('tab', { name: BACKUP_TAB }).click();
  await expect(page).toHaveURL(/#\/settings\?tab=backup/);
  await expect(page.getByTestId('backup-tab')).toBeVisible();
});

test('api_007 the System tab no longer holds the backup, and still holds the support package', async ({ page }) => {
  await signIn(page);
  await page.goto('/#/settings?tab=system');
  // Both cards drawn after the update card, where the backup card used to be.
  await expect(page.getByTestId('updates')).toBeVisible();
  await expect(page.getByTestId('support-package')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Download a backup' })).toHaveCount(0);
  await expect(page.locator('a[href="/api/v1/backup"]')).toHaveCount(0);
  await expect(page.getByTestId('backup-tab')).toHaveCount(0);
});

for (const role of ['operator', 'viewer'] as const) {
  test(`api_007 ${role}: no Backup & restore tab, and its address opens the first tab`, async ({ page, browser }) => {
    const who = { user: `bt-${role}`, pass: `a ${role} password for the backup tab` };
    await signIn(page);
    const csrf = (await (await page.request.get('/api/v1/auth/status')).json()).csrfToken as string;
    const made = await page.request.post('/api/v1/users', { headers: { 'x-csrf-token': csrf }, data: { username: who.user, password: who.pass, role } });
    expect([200, 201, 409], await made.text()).toContain(made.status());
    const context = await browser.newContext({ baseURL: test.info().project.use.baseURL, viewport: { width: 1280, height: 900 }, locale: 'en-US' });
    try {
      const other = await context.newPage();
      listen(other);
      await signIn(other, who);
      await other.goto('/#/settings?tab=backup');
      await expect(other.getByRole('heading', { name: 'Settings' })).toBeVisible();
      await expect(other.getByRole('tab', { name: 'Account' })).toHaveAttribute('aria-selected', 'true');
      await expect(other.getByRole('tab', { name: 'API tokens' })).toBeVisible();
      await expect(other.getByRole('tab', { name: BACKUP_TAB })).toHaveCount(0);
      await expect(other.getByTestId('backup-tab')).toHaveCount(0);
      await expect(other.getByRole('link', { name: 'Download a backup' })).toHaveCount(0);
      // The server refuses them too: the tab is only where an admin finds the button.
      expect((await other.request.get('/api/v1/backup')).status()).toBe(403);
    } finally {
      await context.close();
    }
  });
}
