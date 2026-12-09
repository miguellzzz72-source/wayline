import { expect, test } from '@playwright/test';
import { failOnPageErrors } from './page-errors';

failOnPageErrors(test);

for (const scenario of ['enforce', 'shadow', 'gitops', 'viewer'] as const) {
  test(`api_002 suggested lists: ${scenario}`, async ({ page }) => {
    const url = 'https://example.org/starter.txt';
    const preset = { name: 'starter', title: 'Starter', url, description: 'Balanced' };
    const items = [{ name: 'renamed', source: url, enabled: false, state: 'pending', entries: 0 }];
    const changes: unknown[] = [];
    await page.route('**/api/v1/**', async route => {
      const path = new URL(route.request().url()).pathname.slice('/api/v1'.length);
      let json: unknown = { items: [] };
      if (path === '/auth/status') json = {
        user: { username: 'operator', role: scenario === 'viewer' ? 'viewer' : 'operator' },
        authenticated: true, setupRequired: false, oidc: [], csrfToken: 'test',
      };
      if (path === '/presets/lists') json = [preset, { ...preset, name: 'second', title: 'Second', url: url + '2' }];
      if (path === '/cluster') json = { authority: scenario === 'gitops' ? 'gitops' : 'api' };
      if (path === '/lists') json = { items };
      if (path === '/lists/second' && route.request().method() === 'PUT') {
        changes.push(route.request().postDataJSON());
        items.push({ ...items[0], name: 'second', source: url + '2', enabled: true });
      }
      await route.fulfill({ json });
    });
    await page.goto('/#/lists');
    const editor = page.getByTestId('editor-list');
    await editor.getByTestId('tab-suggested').click();
    const panel = editor.getByTestId('tabpanel-suggested');
    await expect(panel.getByText('Already configured')).toHaveCount(1);
    if (scenario === 'viewer' || scenario === 'gitops') {
      await expect(panel.getByText('Second', { exact: true })).toBeVisible();
      await expect(panel.getByRole('button')).toHaveCount(0);
    } else {
      await panel.getByRole('button', { name: scenario === 'shadow' ? 'Add in shadow mode' : 'Add', exact: true }).click();
      await expect(panel.getByText('Already configured')).toHaveCount(2);
      expect(changes).toEqual([{ url: url + '2', mode: scenario }]);
    }
  });
}

test('api_002 suggested lists: pick from Add list drawer and Customize button', async ({ page }) => {
  const url = 'https://example.org/starter.txt';
  const preset = { name: 'starter', title: 'Starter', url, description: 'Balanced' };
  const second = { name: 'second', title: 'Second', url: url + '2', description: 'Stricter' };
  const items = [{ name: 'renamed', source: url, enabled: true, state: 'ok', entries: 100, unique: 100, hits: 0, overlap: [] }];
  await page.route('**/api/v1/**', async route => {
    const path = new URL(route.request().url()).pathname.slice('/api/v1'.length);
    let json: unknown = { items: [] };
    if (path === '/auth/status') json = {
      user: { username: 'operator', role: 'operator' },
      authenticated: true, setupRequired: false, oidc: [], csrfToken: 'test',
    };
    if (path === '/presets/lists') json = [preset, second];
    if (path === '/cluster') json = { authority: 'api' };
    if (path === '/lists') json = { items };
    await route.fulfill({ json });
  });
  await page.goto('/#/lists');
  const editor = page.getByTestId('editor-list');

  // Open "Add list" drawer directly and pick a suggested list from the dropdown.
  await editor.getByRole('button', { name: 'Add list' }).click();
  const select = page.getByTestId('preset-select');
  await expect(select).toBeVisible();
  await expect(select.locator('option[value="starter"]')).toBeDisabled();
  await select.selectOption('second');
  await expect(page.getByRole('textbox', { name: 'Name', exact: true })).toHaveValue('second');
  await expect(page.getByRole('textbox', { name: 'Download from', exact: true })).toHaveValue(url + '2');
  await expect(page.getByTestId('preset-description')).toHaveText('Stricter');
  await page.keyboard.press('Escape');

  // Switch to Suggested lists tab and click Customize… to open the drawer pre-filled.
  await editor.getByTestId('tab-suggested').click();
  const panel = editor.getByTestId('tabpanel-suggested');
  await panel.getByRole('button', { name: 'Customize…' }).click();
  await expect(page.getByRole('textbox', { name: 'Name', exact: true })).toHaveValue('second');
  await expect(page.getByRole('textbox', { name: 'Download from', exact: true })).toHaveValue(url + '2');
});
