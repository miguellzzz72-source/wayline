// REQ: FLT-005, API-005 (ADR-220) — groups chosen by the site of the node that answers, on the Groups and Clients pages: a
// group's card says which sites it applies at (a group with networks: "Only at …"; a group with none: it is those sites'
// default); the group form has the field; the Clients page lists each site's group for an address whose group depends on the
// site, and nothing of the kind for a device whose group is the same everywhere. The server's half is tested where the
// server is (`flt_005_the_clients_page_lists_every_sites_group`); here its answers are stubbed. Expects the state
// 1-ui.spec.ts leaves (the admin), as 11-mac-withheld.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { failOnPageErrors } from './page-errors';

failOnPageErrors(test);
test.use({ viewport: { width: 1280, height: 900 } });

const ADMIN = { user: 'admin', pass: 'correct horse battery' };

async function signIn(page: Page) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(ADMIN.user);
  await page.getByLabel('Password', { exact: true }).fill(ADMIN.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

const group = (name: string, networks: string[], nodes?: string[]) => ({
  name, priority: 0, lists: null, blockMode: 'null_ip', blockTtlSeconds: 60, networks, ...(nodes ? { nodes } : {}), color: '#4c9ffe',
  queries24h: 0, blocked24h: 0, devicesThisHour: 0, blockedServices: [], schedules: [], schedulesOn: [], safeSearch: false,
  rebindingProtection: false, blockAnswerIps: [], rewrites: [], dns64: false, filterAaaa: false,
});

test('flt_005 a group card says which sites the group applies at', async ({ page }) => {
  await page.route('**/api/v1/groups', (r) =>
    r.fulfill({ json: { items: [group('default', []), group('pop1', ['192.168.1.0/24'], ['site:home1']), group('pop2', ['192.168.1.0/24'], ['site:home2']), group('home1', [], ['site:home1']), group('kids', ['10.9.0.0/24'])] } }),
  );
  await signIn(page);
  await page.goto('/#/groups');
  const cards = page.getByTestId('group-card');
  const pop1 = cards.filter({ hasText: 'pop1' });
  await expect(pop1.getByTestId('group-sites')).toHaveText('Only at home1');
  await expect(cards.filter({ hasText: 'pop2' }).getByTestId('group-sites')).toHaveText('Only at home2');
  // A group with no networks is the default of its sites.
  const home1 = cards.filter({ hasText: /^home1/ });
  await expect(home1).toContainText('devices at home1 that match nothing else');
  await expect(home1.getByTestId('group-sites')).toHaveCount(0);
  // A group with no selector says nothing of sites.
  await expect(cards.filter({ hasText: 'kids' }).getByTestId('group-sites')).toHaveCount(0);
});

test('flt_005 the Clients page lists each site’s group for an address that depends on the site', async ({ page }) => {
  await page.route('**/api/v1/clients', (r) =>
    r.fulfill({
      json: {
        items: [
          { name: 'attic-tv', match: ['192.168.1.50'], groups: [], effectiveGroups: [], groupsFrom: 'site', source: 'api', kind: null, identity: null, groupsBySite: [{ site: 'home1', groups: ['kids'] }, { site: 'home2', groups: ['guests'] }, { groups: ['default'] }] },
          { name: 'hall-cam', match: ['10.9.0.31'], groups: [], effectiveGroups: ['kids'], groupsFrom: 'network', source: 'api', kind: null, identity: null },
        ],
      },
    }),
  );
  await signIn(page);
  await page.goto('/#/clients?tab=devices');
  const rows = page.locator('section.card', { hasText: 'Devices' }).locator('tbody tr');
  const tv = rows.filter({ hasText: 'attic-tv' });
  const sites = tv.getByTestId('client-groups-by-site');
  await expect(sites.locator('div')).toHaveCount(3);
  await expect(sites.locator('div').nth(0)).toContainText('at home1');
  await expect(sites.locator('div').nth(0).locator('.group-chip')).toHaveText('kids');
  await expect(sites.locator('div').nth(1)).toContainText('at home2');
  await expect(sites.locator('div').nth(1).locator('.group-chip')).toHaveText('guests');
  await expect(sites.locator('div').nth(2)).toContainText('anywhere else');
  await expect(tv).toContainText('depends on the site of the node that answers');
  // One group everywhere: the page is as it was.
  const cam = rows.filter({ hasText: 'hall-cam' });
  await expect(cam.locator('.group-chip')).toHaveText('kids');
  await expect(cam.getByTestId('client-groups-by-site')).toHaveCount(0);
});
