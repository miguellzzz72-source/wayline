// REQ: API-001, API-005, AGT-001 — built-in API explorer under Settings -> API tokens:
// pure OpenAPI helper unit tests, collapsed default state, lazy load of `/api/v1/openapi.json`,
// session request, one-click "Test in explorer" with Bearer isolation (`credentials: 'omit'`,
// no sign-out on 401/403), `dryRun=true` default + two-step live write confirmation, and zero
// sideways scroll at 360 px. Expects the state 1-ui.spec.ts leaves (the admin).
import { expect, test, type Page } from '@playwright/test';
import { buildCurl, buildRequestUrl, exampleFromSchema, parseOpenApi, resolveSchema } from '../../src/lib/openapi';
import { failOnPageErrors } from './page-errors';

failOnPageErrors(test);

const ADMIN = { user: 'admin', pass: 'correct horse battery' };

async function signIn(page: Page) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(ADMIN.user);
  await page.getByLabel('Password', { exact: true }).fill(ADMIN.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

test('api_001 openapi helpers parse schemas safely, build URLs, and redact curl', () => {
  const schemas = {
    Node: {
      type: 'object',
      required: ['name'],
      properties: {
        name: { type: 'string', example: 'alpha' },
        child: { $ref: '#/components/schemas/Node' },
      },
    },
  };
  expect(resolveSchema({ $ref: '#/components/schemas/Node' }, schemas)?.type).toBe('object');
  const sample = exampleFromSchema({ $ref: '#/components/schemas/Node' }, schemas) as Record<string, unknown>;
  expect(sample.name).toBe('alpha');

  const parsed = parseOpenApi({
    info: { version: '0.11.0' },
    tags: [{ name: 'system', description: 'System' }],
    paths: {
      '/api/v1/items/{id}': {
        put: {
          tags: ['system'],
          summary: 'Update item',
          parameters: [
            { name: 'id', in: 'path', required: true, schema: { type: 'string' } },
            { name: 'dryRun', in: 'query', schema: { type: 'boolean' } },
          ],
          requestBody: {
            required: true,
            content: { 'application/json': { schema: { $ref: '#/components/schemas/Node' } } },
          },
          responses: { '200': { content: { 'application/json': {} } } },
        },
      },
    },
    components: { schemas },
  });
  expect(parsed.ops).toHaveLength(1);
  expect(parsed.ops[0].hasDryRun).toBe(true);
  expect(parsed.ops[0].mutating).toBe(true);

  const url = buildRequestUrl('/api/v1/items/{id}', { id: 'a/b' }, { dryRun: true, empty: '' });
  expect(url).toBe('/api/v1/items/a%2Fb?dryRun=true');

  const curl = buildCurl({
    origin: 'http://dns.lan:8053',
    method: 'PUT',
    url,
    headers: { 'X-Wayline-Reason': 'testing', Authorization: 'Bearer secret', 'X-CSRF-Token': 'csrf' },
    body: '{"name":"alpha"}',
  });
  expect(curl).toContain("Authorization: Bearer $WAYLINE_TOKEN");
  expect(curl).not.toContain('secret');
  expect(curl).not.toContain('csrf');
  expect(curl).toContain('X-Wayline-Reason: testing');
  expect(curl).toContain('-X PUT');
});

test('api_005 explorer starts collapsed, loads spec on demand, and runs a session GET', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await signIn(page);
  await page.goto('/#/settings?tab=tokens');

  const card = page.getByTestId('api-explorer-card');
  await expect(card).toBeVisible();
  // Collapsed by default: explorer body is not rendered yet.
  await expect(page.getByTestId('api-explorer')).toHaveCount(0);

  await card.getByTestId('api-explorer-toggle').click();
  await expect(page.getByTestId('api-explorer')).toBeVisible();

  // Filter and select GET /api/v1/system/info
  await page.getByTestId('explorer-search').fill('/api/v1/system/info');
  await page.getByTestId('explorer-op-GET-/api/v1/system/info').click();
  await page.getByTestId('explorer-send').click();

  await expect(page.getByTestId('explorer-status')).toContainText('200');
  await expect(page.getByTestId('explorer-response-body')).toContainText('"version"');
  await expect(page.getByTestId('explorer-curl-preview')).toContainText('/api/v1/system/info');
});

test('api_005 testing a newly created read token isolates Bearer auth and guards live writes', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await signIn(page);
  await page.goto('/#/settings?tab=tokens');

  // Create a read-only token and click "Test in explorer".
  const tokenName = `explorer-ro-${Date.now()}`;
  await page.getByLabel('Token name').fill(tokenName);
  await page.getByRole('button', { name: 'Create token' }).click();
  await expect(page.getByTestId('test-token-in-explorer')).toBeVisible();
  await page.getByTestId('test-token-in-explorer').click();

  await expect(page.getByTestId('api-explorer')).toBeVisible();
  await expect(page.getByTestId('explorer-auth-bearer')).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByTestId('explorer-bearer-input')).toHaveValue(/^tt_/);

  // 1) Read-only token succeeds on GET /api/v1/system/info.
  await page.getByTestId('explorer-search').fill('/api/v1/system/info');
  await page.getByTestId('explorer-op-GET-/api/v1/system/info').click();
  await page.getByTestId('explorer-send').click();
  await expect(page.getByTestId('explorer-status')).toContainText('200');

  // 2) Mutating route defaults dryRun=true; unchecking it requires live confirmation;
  //    a read-only token receives 403 (proving the admin session cookie was NOT sent!).
  await page.getByTestId('explorer-search').fill('/api/v1/lists/{name}');
  await page.getByTestId('explorer-op-PUT-/api/v1/lists/{name}').click();
  await expect(page.getByTestId('explorer-query-dryRun')).toBeChecked();
  await page.getByTestId('explorer-path-name').fill('probe-list');

  // Uncheck dryRun -> first click asks for confirmation instead of sending immediately.
  await page.getByTestId('explorer-query-dryRun').uncheck();
  await page.getByTestId('explorer-send').click();
  await expect(page.getByTestId('explorer-confirm-live')).toBeVisible();
  await page.getByTestId('explorer-confirm-send').click();
  await expect(page.getByTestId('explorer-status')).toContainText('403');

  // 3) An invalid Bearer token returns 401 without signing the user out of the web UI.
  await page.getByTestId('explorer-bearer-input').fill('tt_bad_invalid');
  await page.getByTestId('explorer-search').fill('/api/v1/system/info');
  await page.getByTestId('explorer-op-GET-/api/v1/system/info').click();
  await page.getByTestId('explorer-send').click();
  await expect(page.getByTestId('explorer-status')).toContainText('401');
  // Still signed in on Settings (not redirected to sign-in form).
  await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible();

  // Clean up: revoke the test token.
  const row = page.locator('tbody tr', { hasText: tokenName });
  await row.getByRole('button', { name: 'Revoke' }).click();
  await expect(row).toHaveCount(0);
});

test('api_005 explorer has no sideways scroll at 360 px', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  await signIn(page);
  await page.goto('/#/settings?tab=tokens');
  await page.getByTestId('api-explorer-toggle').click();
  await expect(page.getByTestId('api-explorer')).toBeVisible();
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(1);
});
