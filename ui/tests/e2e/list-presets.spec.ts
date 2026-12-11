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
    await page.getByText('Suggested lists', { exact: true }).click();
    const panel = page.locator('details').filter({ hasText: 'Suggested lists' });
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
