// REQ: OBS-033 — the Changes list of Settings → System is paged: 25 rows a page (25, 50 or 100 by the page-size choice), Previous
// and Next, the range as text ("26–50 of 120") in a polite live region, the controls hidden when the filtered list fits one
// page (25 rows or fewer), the first page again after a new kind, filter text or page size, and the 30-second poll never moving
// the page (a list that shrank goes to its last page). The annotations answer is mocked (the real server has a handful), with
// the kind filter the server applies; the poll is read under the page's own clock (`page.clock`), as 12-health-poll-page.spec.ts
// does. Expects the state 1-ui.spec.ts leaves (the admin), as 8-i18n-pages.spec.ts does.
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

const NOW_MS = Date.now();

/** `n` changes, newest first: "change 120" … "change 001". Every third is a note; only the oldest names a node. */
function changes(n: number) {
  return Array.from({ length: n }, (_, k) => {
    const i = n - k;
    return {
      actor: 'admin', href: null, kind: i % 3 === 0 ? 'note' : 'config.applied', node: i === 1 ? 'lab' : null, nodes: [], seq: i,
      summary: `change ${String(i).padStart(3, '0')}`, t: new Date(NOW_MS - k * 60_000).toISOString(), tUnixMs: NOW_MS - k * 60_000,
    };
  });
}

/** What the mock holds now, and how often the Settings list (`limit=200`) asked. */
type Feed = { total: number; asked: number };

async function mock(page: Page, feed: Feed) {
  await page.route('**/api/v1/annotations?**', (route) => {
    const q = new URL(route.request().url()).searchParams;
    if (q.get('limit') === '200') feed.asked++;
    const kinds = q.get('kinds')?.split(',');
    const items = changes(feed.total).filter((a) => !kinds || kinds.includes(a.kind));
    return route.fulfill({ json: { items: items.slice(0, Number(q.get('limit') ?? 200)), truncated: false } });
  });
}

async function openList(page: Page, feed: Feed) {
  await mock(page, feed);
  await signIn(page);
  await page.goto('/#/settings?tab=system');
  await expect(page.getByTestId('changes-list').locator('tbody tr').first()).toBeVisible();
}

const list = (page: Page) => page.getByTestId('changes-list');
const rows = (page: Page) => list(page).locator('tbody tr');
const range = (page: Page) => page.getByTestId('changes-range');
const prev = (page: Page) => page.getByTestId('changes-prev');
const next = (page: Page) => page.getByTestId('changes-next');

test('obs_033 changes paging: 120 changes show 25 a page, Previous and Next walk them, 100 a page makes two pages', async ({ page }) => {
  await openList(page, { total: 120, asked: 0 });
  // The first page: 25 rows, the newest first, nothing before it.
  await expect(rows(page)).toHaveCount(25);
  await expect(range(page)).toHaveText('1–25 of 120');
  await expect(rows(page).first()).toContainText('change 120');
  await expect(rows(page).last()).toContainText('change 096');
  await expect(prev(page)).toBeDisabled();
  await expect(next(page)).toBeEnabled();
  // The Node column is decided over the whole list: the only node is on the last page and the first page has its column.
  await expect(list(page).getByRole('columnheader')).toHaveText(['When', 'Node', 'What', 'Who']);
  // The footnote still names the 200 and now the page size.
  await expect(list(page)).toContainText('The last 200 configuration versions');
  await expect(list(page)).toContainText('Shown 25 at a time by default.');

  await next(page).click();
  await expect(range(page)).toHaveText('26–50 of 120');
  await expect(rows(page)).toHaveCount(25);
  await expect(rows(page).first()).toContainText('change 095');
  await expect(rows(page).last()).toContainText('change 071');
  await expect(prev(page)).toBeEnabled();
  await expect(list(page).getByRole('columnheader')).toHaveCount(4);

  // From the keyboard: the buttons are real buttons.
  await next(page).focus();
  await page.keyboard.press('Enter');
  await expect(range(page)).toHaveText('51–75 of 120');
  await prev(page).focus();
  await page.keyboard.press('Space');
  await expect(range(page)).toHaveText('26–50 of 120');

  // The last page has what is left, and Next is off.
  await next(page).click();
  await next(page).click();
  await next(page).click();
  await expect(range(page)).toHaveText('101–120 of 120');
  await expect(rows(page)).toHaveCount(20);
  await expect(rows(page).last()).toContainText('change 001');
  await expect(next(page)).toBeDisabled();
  await expect(prev(page)).toBeEnabled();
  // A new page size starts again at the first page.
  await page.getByTestId('changes-size').selectOption('50');
  await expect(range(page)).toHaveText('1–50 of 120');
  await expect(rows(page)).toHaveCount(50);
  await page.getByTestId('changes-size').selectOption('100');
  await expect(range(page)).toHaveText('1–100 of 120');
  await expect(rows(page)).toHaveCount(100);
  await expect(prev(page)).toBeDisabled();
  await next(page).click();
  await expect(range(page)).toHaveText('101–120 of 120');
  await expect(rows(page)).toHaveCount(20);
  await expect(next(page)).toBeDisabled();
  await page.getByTestId('changes-size').selectOption('25');
  await expect(range(page)).toHaveText('1–25 of 120');
});

test('obs_033 changes paging: a new kind or filter text starts again at the first page and the range counts the filtered rows', async ({ page }) => {
  await openList(page, { total: 120, asked: 0 });
  await next(page).click();
  await next(page).click();
  await expect(range(page)).toHaveText('51–75 of 120');
  // The kind: every third is a note, 40 of them.
  await list(page).getByLabel('Kind of change').selectOption('note');
  await expect(range(page)).toHaveText('1–25 of 40');
  await expect(rows(page)).toHaveCount(25);
  await next(page).click();
  await expect(range(page)).toHaveText('26–40 of 40');
  await expect(rows(page)).toHaveCount(15);
  await expect(next(page)).toBeDisabled();
  await list(page).getByLabel('Kind of change').selectOption('');
  await expect(range(page)).toHaveText('1–25 of 120');
  // The filter text: 99 changes have "change 0"; typing starts at page 1; a text that leaves one page's worth has no controls.
  await next(page).click();
  await next(page).click();
  await expect(range(page)).toHaveText('51–75 of 120');
  const filter = list(page).getByRole('searchbox', { name: 'Filter changes' });
  await filter.fill('change 0');
  await expect(range(page)).toHaveText('1–25 of 99');
  await expect(rows(page)).toHaveCount(25);
  await filter.fill('change 07');
  await expect(rows(page)).toHaveCount(10);
  await expect(page.getByTestId('changes-pager')).toHaveCount(0);
  await filter.fill('');
  await expect(range(page)).toHaveText('1–25 of 120');
  // Nothing matches: the empty note, no controls.
  await filter.fill('no such change');
  await expect(list(page).locator('p.empty')).toBeVisible();
  await expect(page.getByTestId('changes-pager')).toHaveCount(0);
});

test('obs_033 changes paging: a list of 25 or fewer has no controls, 26 has them', async ({ page }) => {
  const feed: Feed = { total: 10, asked: 0 };
  await openList(page, feed);
  await expect(rows(page)).toHaveCount(10);
  await expect(page.getByTestId('changes-pager')).toHaveCount(0);
  await expect(list(page)).toContainText('Shown 25 at a time by default.');
  feed.total = 25;
  await page.reload();
  await expect(rows(page)).toHaveCount(25);
  await expect(page.getByTestId('changes-pager')).toHaveCount(0);
  feed.total = 26;
  await page.reload();
  await expect(rows(page)).toHaveCount(25);
  await expect(range(page)).toHaveText('1–25 of 26');
  await next(page).click();
  await expect(range(page)).toHaveText('26–26 of 26');
  await expect(rows(page)).toHaveCount(1);
});

test('obs_033 changes paging: the range is a polite live region and the controls have names', async ({ page }) => {
  await openList(page, { total: 120, asked: 0 });
  await expect(range(page)).toHaveAttribute('aria-live', 'polite');
  const pager = page.getByRole('group', { name: 'Pages of changes' });
  await expect(pager.getByRole('button', { name: 'Previous' })).toBeVisible();
  await expect(pager.getByRole('button', { name: 'Next' })).toBeVisible();
  await expect(pager.getByRole('combobox', { name: 'Changes per page' })).toHaveValue('25');
});

test('obs_033 changes paging: at 360 px the controls stay on the screen', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  await openList(page, { total: 120, asked: 0 });
  await expect(range(page)).toHaveText('1–25 of 120');
  for (const part of [page.getByTestId('changes-pager'), prev(page), range(page), next(page), page.getByTestId('changes-size')]) {
    const box = await part.boundingBox();
    expect(box, 'drawn').not.toBeNull();
    expect(box!.x, 'inside on the left').toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width, 'inside on the right').toBeLessThanOrEqual(360);
  }
});

test('obs_033 changes paging: the 30-second poll keeps the page, and a list that shrank goes to its last page', async ({ page }) => {
  const feed: Feed = { total: 120, asked: 0 };
  await page.clock.install();
  await mock(page, feed);
  await signIn(page);
  await page.goto('/#/settings?tab=system');
  await expect(range(page)).toHaveText('1–25 of 120');
  await page.clock.pauseAt(Date.now() + 1000);
  /** The page's own clock moves 30 s and the poll asks once more; each caller then waits for what the answer changes on the page. */
  const poll = async () => {
    const before = feed.asked;
    await page.clock.runFor(30_000);
    await expect.poll(() => feed.asked).toBeGreaterThan(before);
  };
  await next(page).click();
  await next(page).click();
  await expect(range(page)).toHaveText('51–75 of 120');
  // A change arrived: the poll's answer holds 121, and the page is still the third (its rows moved down by one).
  feed.total = 121;
  await poll();
  await expect(range(page)).toHaveText('51–75 of 121');
  await expect(rows(page).first()).toContainText('change 071');
  // Another: still the third page.
  feed.total = 122;
  await poll();
  await expect(range(page)).toHaveText('51–75 of 122');
  await expect(rows(page).first()).toContainText('change 072');
  // The list shrank to 30: the third page is gone, the last one (26–30) shows.
  feed.total = 30;
  await poll();
  await expect(range(page)).toHaveText('26–30 of 30');
  await expect(rows(page)).toHaveCount(5);
  await expect(next(page)).toBeDisabled();
  // Down to 10 rows: no controls; and when it grows again it starts from the first page, not from the page it was on.
  feed.total = 10;
  await poll();
  await expect(rows(page)).toHaveCount(10);
  await expect(page.getByTestId('changes-pager')).toHaveCount(0);
  feed.total = 120;
  await poll();
  await expect(range(page)).toHaveText('1–25 of 120');
});
