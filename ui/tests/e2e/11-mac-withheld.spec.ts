// REQ: FLT-006, API-010, OBS-005 (ADR-210) — "Name this device…" says why it offers no MAC address when a router lists the
// address but its MAC isn't offered: the identity's `recognition.macWithheld` (a router list more than 15 minutes old, one that
// isn't sure, a MAC that can't recognize a device, another server's router list that isn't sure, or the setting turned off). A
// one-node test server has no router, so the identity read is the real answer with its recognition stubbed (the server's half is
// tested where the server is, `api_010_recognition_*`); the address's row on the Clients page comes from a real query. A MAC
// that is offered comes with no such sentence, and a value this build doesn't know shows nothing. Expects the state 1-ui.spec.ts
// leaves (the admin), as 10-quick-rule-mac.spec.ts does.
import { expect, test, type Page } from '@playwright/test';
import { query } from './dns';
import { failOnPageErrors } from './page-errors';

failOnPageErrors(test);
test.use({ viewport: { width: 1280, height: 900 } });

const ADMIN = { user: 'admin', pass: 'correct horse battery' };
/** A loopback address no other test uses, and a name answered locally (no upstream, no list needed). */
const ADDR = '127.0.0.73';
const NAME = 'nas.e2e.test';
const MAC = '02:00:00:00:00:73';

type Recognition = Record<string, unknown>;

/** Each reason, and the sentence the dialog says for it. */
const REASONS: [string, string][] = [
  ['router_stale', "Your router's list is more than 15 minutes old, so its MAC address for this device isn't offered until the next read."],
  ['router_uncertain', "Your router's list doesn't say for sure which device is at this address, so its MAC address isn't offered."],
  ['unusable_mac', 'Your router lists this address without a MAC address that can recognize a device.'],
  ['member_withheld', "Another server's router list doesn't say for sure which device is at this address, or the servers' lists disagree."],
  ['router_macs_off', "Recognition by the routers' MAC addresses is off."],
];

async function signIn(page: Page) {
  await page.goto('/');
  await page.getByLabel('Username', { exact: true }).fill(ADMIN.user);
  await page.getByLabel('Password', { exact: true }).fill(ADMIN.pass);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
}

/** The identity read of the address, with its recognition replaced by what `stub()` says now. Returns how many reads were answered. */
async function stubRecognition(page: Page, stub: () => Recognition) {
  let reads = 0;
  await page.route(`**/api/v1/clients/${ADDR}/identity`, async (route) => {
    reads++;
    const body = await (await route.fetch()).json();
    body.recognition = stub();
    await route.fulfill({ status: 200, contentType: 'application/json', json: body });
  });
  return () => reads;
}

/** The address's row in "Seen in the last hour", once the node has counted its query. */
async function seenRow(page: Page) {
  await query(NAME, 1, 15354, ADDR).catch(() => -1);
  await page.goto('/#/clients');
  const row = page.locator('section.card', { hasText: 'Seen in the last hour' }).locator('tbody tr', { hasText: ADDR });
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 2000 });
  }).toPass({ timeout: 20_000 });
  return row;
}

/** Opens "Name this device…" for the address and waits for the form (it renders once the identity read is answered). */
async function openNaming(page: Page, row: Awaited<ReturnType<typeof seenRow>>, reads: () => number) {
  const before = reads();
  await row.getByRole('button', { name: ADDR, exact: true }).click();
  await row.getByRole('menuitem', { name: 'Name this device…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Name this device', exact: true });
  await expect(dialog.getByLabel('Name', { exact: true })).toBeVisible();
  expect(reads(), 'the dialog read the identity of the address').toBeGreaterThan(before);
  return dialog;
}

async function closeNaming(page: Page) {
  const dialog = page.getByRole('dialog', { name: 'Name this device', exact: true });
  // The dialog's own Close button (its header's ✕ is labelled Close too).
  await dialog.getByRole('button', { name: 'Close', exact: true }).filter({ hasText: 'Close' }).click();
  await expect(dialog).toHaveCount(0);
}

test('api_010 the naming dialog says why it offers no MAC', async ({ page }) => {
  await signIn(page);
  let next: Recognition = { identifiedBy: 'cidr' };
  const reads = await stubRecognition(page, () => next);
  try {
    const row = await seenRow(page);
    for (const [reason, sentence] of REASONS) {
      next = { identifiedBy: 'cidr', macWithheld: reason };
      const dialog = await openNaming(page, row, reads);
      await expect(dialog.getByTestId('mac-withheld'), reason).toHaveText(sentence);
      // Nothing to choose: there is no MAC to recognize the device by.
      await expect(dialog.getByTestId('recognize-by')).toHaveCount(0);
      await closeNaming(page);
    }
    // A reason this build doesn't know (a newer server's) says nothing rather than something wrong.
    next = { identifiedBy: 'cidr', macWithheld: 'a_newer_reason' };
    let dialog = await openNaming(page, row, reads);
    await expect(dialog.getByTestId('mac-withheld')).toHaveCount(0);
    await closeNaming(page);
    // At phone width the sentence wraps inside the dialog: nothing sticks out sideways.
    next = { identifiedBy: 'cidr', macWithheld: 'router_stale' };
    dialog = await openNaming(page, row, reads);
    await page.setViewportSize({ width: 360, height: 740 });
    const sentence = dialog.getByTestId('mac-withheld');
    await expect(sentence).toBeVisible();
    const fits = await dialog.evaluate((el) => {
      const box = el.getBoundingClientRect();
      const p = el.querySelector('[data-testid="mac-withheld"]');
      const pBox = p?.getBoundingClientRect();
      const body = el.querySelector('.body');
      return {
        dialog: box.left >= -1 && box.right <= innerWidth + 1,
        sentence: !!pBox && pBox.left >= -1 && pBox.right <= innerWidth + 1,
        body: !body || body.scrollWidth <= body.clientWidth + 1,
      };
    });
    expect(fits).toEqual({ dialog: true, sentence: true, body: true });
    await page.setViewportSize({ width: 1280, height: 900 });
    await closeNaming(page);
  } finally {
    await page.unroute(`**/api/v1/clients/${ADDR}/identity`);
  }
});

test('api_010 no withheld sentence when a MAC is offered', async ({ page }) => {
  await signIn(page);
  let next: Recognition = { identifiedBy: 'cidr', mac: MAC, macFrom: 'router' };
  const reads = await stubRecognition(page, () => next);
  try {
    const row = await seenRow(page);
    // The router's MAC is offered: the choice is there, and no reason is said.
    let dialog = await openNaming(page, row, reads);
    await expect(dialog.getByTestId('recognize-by')).toBeVisible();
    await expect(dialog.getByTestId('mac-withheld')).toHaveCount(0);
    await closeNaming(page);
    // The server never sends both, but if it did, the MAC that is offered wins over the reason.
    next = { identifiedBy: 'cidr', mac: MAC, macFrom: 'router', macWithheld: 'router_stale' };
    dialog = await openNaming(page, row, reads);
    await expect(dialog.getByTestId('recognize-by')).toBeVisible();
    await expect(dialog.getByTestId('mac-withheld')).toHaveCount(0);
    await closeNaming(page);
    // No MAC and no reason (no router lists the address): nothing about a MAC at all.
    next = { identifiedBy: 'cidr' };
    dialog = await openNaming(page, row, reads);
    await expect(dialog.getByTestId('recognize-by')).toHaveCount(0);
    await expect(dialog.getByTestId('mac-withheld')).toHaveCount(0);
    await closeNaming(page);
  } finally {
    await page.unroute(`**/api/v1/clients/${ADDR}/identity`);
  }
});
