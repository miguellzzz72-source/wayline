// REQ: API-012 (ADR-189 amendment) — the language setting, in the browser against the real server: what it lists
// (the browser's language, English, and each offered language by its own name with its completion), where it is
// (Settings → Account in both detail views, and the sign-in page), that a choice is kept in this browser and
// reloads the page, that a browser whose languages prefer an offered language gets it on the first load and can
// go back to English for good, that a browser set to a language that is not offered stays English, what a browser
// that would not keep the choice sees, what a test language pack in this browser does to it, and that it fits at
// 360 px in each language. The logic without a browser is 7-i18n-setting.spec.ts; the figure's arithmetic
// 7-i18n-check.spec.ts. The tests sign in once for real as the suite's admin (as 9-devpack.spec.ts does; the admin
// is created from the setup token when this file runs alone), keep the cookies only, and give each test a fresh
// context.
import { expect, test, type Browser, type BrowserContext, type Page } from '@playwright/test';
import { createHash } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { gunzipSync } from 'node:zlib';
import * as lib from '../../scripts/i18n-lib.mjs';
import { ownName } from '../../src/lib/i18n/names';
import { failOnPageErrors, listen } from './page-errors';

failOnPageErrors(test);

const UI = resolve(import.meta.dirname, '../..');
const ADMIN = { user: 'admin', pass: 'correct horse battery' };
const KEY = 'wayline.locale';
const PACK_KEY = 'wayline.devpack';
const DAY = 86_400_000;

// The languages this build offers, and their completion as the report computes it: the page shows the same figures.
const CHECK = lib.check(UI, { ratchets: false }) as { shipped: Record<string, { offered: boolean; percent: number }> };
const OFFERED = Object.entries(CHECK.shipped)
  .filter(([, s]) => s.offered)
  .map(([tag, s]) => ({ tag, name: ownName(tag) as string, percent: s.percent }))
  .sort((a, b) => (a.tag < b.tag ? -1 : 1));
/** The browser language that asks for an offered language. */
const BROWSER: Record<string, string> = { 'fr-FR': 'fr-FR', 'ru-RU': 'ru-RU', 'zh-Hans': 'zh-CN' };

/** This web UI's build as the build wrote it: the src of the built page's one module script. */
function builtEntry(): string {
  const dist = join(UI, 'dist');
  const html = existsSync(join(dist, 'index.html')) ? readFileSync(join(dist, 'index.html'), 'utf8') : gunzipSync(readFileSync(join(dist, 'index.html.gz'))).toString('utf8');
  const modules = [...html.matchAll(/<script\b[^>]*>/g)].map((m) => m[0]).filter((s) => /\btype="module"/.test(s));
  const src = modules.length === 1 ? /\bsrc="([^"]+)"/.exec(modules[0])?.[1] : undefined;
  if (!src?.startsWith('/assets/')) throw new Error(`the built page's module scripts: ${JSON.stringify(modules)}`);
  return src;
}

let signedIn: { cookies: Awaited<ReturnType<BrowserContext['storageState']>>['cookies']; origins: [] };
let COMMIT = '';
let ENTRY = '';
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
  } else {
    await page.getByLabel('Username', { exact: true }).fill(ADMIN.user);
    await page.getByLabel('Password', { exact: true }).fill(ADMIN.pass);
    await page.getByRole('button', { name: 'Sign in' }).click();
  }
  await expect(page.getByRole('heading', { name: 'Dashboard' }).first()).toBeVisible({ timeout: 30_000 });
  COMMIT = (await (await page.request.get('/api/v1/system/info')).json()).build.commit;
  ENTRY = builtEntry();
  signedIn = { cookies: (await context.storageState()).cookies, origins: [] };
  await context.close();
});

/** A fresh context for a browser that prefers `locale` (signed in unless `signedOut`), and its page. */
async function fresh(browser: Browser, o: { locale?: string; signedOut?: boolean; width?: number; init?: () => void } = {}) {
  const context = await browser.newContext({
    baseURL: test.info().project.use.baseURL,
    locale: o.locale ?? 'en-US',
    storageState: o.signedOut ? undefined : signedIn,
    viewport: o.width ? { width: o.width, height: 800 } : undefined,
  });
  if (o.init) await context.addInitScript(o.init);
  const page = await context.newPage();
  listen(page);
  return { context, page };
}
const stored = (page: Page) => page.evaluate((k) => localStorage.getItem(k), KEY);
const html = (page: Page) => page.locator('html');
const setting = (page: Page) => page.getByTestId('language-setting');
const option = (page: Page, which: string) => page.getByTestId(`language-${which}`);
/** Clicks (or presses Enter on) an option and waits for the page it reloads into. */
async function pick(page: Page, which: string, by: 'click' | 'keyboard' = 'click') {
  const loaded = page.waitForEvent('load');
  if (by === 'click') await option(page, which).click();
  else {
    await option(page, which).focus();
    await page.keyboard.press('Enter');
  }
  await loaded;
}

test('api_012 the setting lists the browser, English and each offered language with its completion, in both views', async ({ browser }) => {
  // Exactly the three languages of this release, none under the 80 % an offered language keeps to.
  expect(OFFERED.map((l) => l.tag), 'the languages this release offers').toEqual(['fr-FR', 'ru-RU', 'zh-Hans']);
  const { context, page } = await fresh(browser);
  await page.goto('/#/settings?tab=account');
  await expect(setting(page)).toBeVisible();
  // Not behind the Advanced view: in Simple it is there, and in Advanced still.
  await expect(page.getByRole('button', { name: 'Simple', exact: true })).toHaveAttribute('aria-pressed', 'true');
  for (const view of ['Advanced', 'Simple']) {
    await page.getByRole('button', { name: view, exact: true }).click();
    await expect(setting(page)).toBeVisible();
  }
  // The choices, in order: the browser's language, English, then each language by its own name and its completion.
  const group = setting(page).getByRole('group');
  await expect(group.getByRole('button')).toHaveText(["Browser's language", 'English', ...OFFERED.map((l) => `${l.name} · ${l.percent}%`)]);
  for (const l of OFFERED) {
    // The name is the language's own, marked with its language so that a screen reader says it right.
    await expect(option(page, l.tag).locator(`[lang="${l.tag}"]`)).toHaveText(l.name);
    await expect(option(page, l.tag)).toHaveAccessibleName(`${l.name} · ${l.percent}%`);
  }
  await expect(option(page, 'en').locator('[lang="en"]')).toHaveText('English');
  // The current choice is marked: nothing stored yet, so the browser's language.
  await expect(option(page, 'auto')).toHaveAttribute('aria-pressed', 'true');
  for (const which of ['en', ...OFFERED.map((l) => l.tag)]) await expect(option(page, which)).toHaveAttribute('aria-pressed', 'false');
  // What stays English, and that choosing reloads.
  await expect(page.getByTestId('language-note')).toContainText("The in-app help and the server's own messages stay in English.");
  await expect(page.getByTestId('language-note')).toContainText('Choosing a language reloads this page.');
  // One figure: the report prints the same percent for each language as the setting shows.
  const report = lib.formatReport(lib.check(UI, { ratchets: false }));
  for (const l of OFFERED) expect(report).toMatch(new RegExp(`"${l.tag}": \\d+ of \\d+ messages \\(${l.percent}%\\)`));
  expect(await stored(page)).toBeNull();
  await context.close();
});

test('api_012 a choice is kept in this browser, reloads the page, and outlasts ?lang=', async ({ browser }) => {
  const { context, page } = await fresh(browser);
  // `?lang=` applies to one page load: a choice made on such a page must not meet it again after the reload.
  await page.goto('/?lang=en-XA#/settings?tab=account');
  await expect(html(page)).toHaveAttribute('lang', 'en-XA');
  for (const l of OFFERED) {
    await pick(page, l.tag);
    await expect(html(page)).toHaveAttribute('lang', l.tag);
    expect(await stored(page)).toBe(l.tag);
    expect(page.url()).not.toContain('lang=');
    expect(page.url()).toContain('#/settings?tab=account');
    // The choice is marked after the reload, and a further reload keeps it.
    await expect(option(page, l.tag)).toHaveAttribute('aria-pressed', 'true');
    await page.reload();
    await expect(html(page)).toHaveAttribute('lang', l.tag);
    await expect(option(page, l.tag)).toHaveAttribute('aria-pressed', 'true');
  }
  // The same choice by the keyboard: Enter on a focused option.
  await pick(page, 'en', 'keyboard');
  await expect(html(page)).toHaveAttribute('lang', 'en');
  expect(await stored(page)).toBe('en');
  await expect(option(page, 'en')).toHaveAttribute('aria-pressed', 'true');
  // Clicking the already-stored choice while `?lang=` overrides the page still strips `?lang=` and reloads.
  await page.goto('/?lang=fr-FR#/settings?tab=account');
  await expect(html(page)).toHaveAttribute('lang', 'fr-FR');
  await pick(page, 'en');
  await expect(html(page)).toHaveAttribute('lang', 'en');
  expect(page.url()).not.toContain('lang=');
  expect(page.url()).toContain('#/settings?tab=account');
  // The browser's language removes the stored choice.
  await pick(page, 'auto');
  expect(await stored(page)).toBeNull();
  await expect(option(page, 'auto')).toHaveAttribute('aria-pressed', 'true');
  await context.close();
});

test('api_012 a browser that prefers an offered language gets it on the first load, and English sticks once chosen', async ({ browser }) => {
  expect(OFFERED.map((l) => l.tag), 'the languages this release offers').toEqual(['fr-FR', 'ru-RU', 'zh-Hans']);
  for (const l of OFFERED) {
    const { context, page } = await fresh(browser, { locale: BROWSER[l.tag] });
    await page.goto('/#/settings?tab=account');
    // First load: the language of the browser's list, with the setting visible and "the browser's language" marked.
    await expect(html(page)).toHaveAttribute('lang', l.tag);
    await expect(setting(page)).toBeVisible();
    await expect(option(page, 'auto')).toHaveAttribute('aria-pressed', 'true');
    // The way back: English, kept across a reload and across a new page in the same browser.
    await pick(page, 'en');
    await expect(html(page)).toHaveAttribute('lang', 'en');
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
    await page.reload();
    await expect(html(page)).toHaveAttribute('lang', 'en');
    const other = await context.newPage();
    await other.goto('/#/queries');
    await expect(html(other)).toHaveAttribute('lang', 'en');
    await expect(other.getByRole('heading', { name: 'Query log' }).first()).toBeVisible();
    // And the browser's language again gives the first load back.
    await pick(page, 'auto');
    await expect(html(page)).toHaveAttribute('lang', l.tag);
    await context.close();
  }
});

test('api_012 a browser set to a language that is not offered stays English', async ({ browser }) => {
  for (const locale of ['de-DE', 'ja-JP', 'zh-TW']) {
    const { context, page } = await fresh(browser, { locale });
    await page.goto('/#/settings?tab=account');
    await expect(html(page), locale).toHaveAttribute('lang', 'en');
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
    // The setting is there (other languages are offered), at the browser's language, and lists none of its own.
    await expect(option(page, 'auto')).toHaveAttribute('aria-pressed', 'true');
    await expect(setting(page).getByRole('group').getByRole('button')).toHaveCount(2 + OFFERED.length);
    await context.close();
  }
});

test('api_012 the sign-in page has the setting, readable in a language the reader does not know', async ({ browser }) => {
  expect(OFFERED.map((l) => l.tag), 'the languages this release offers').toEqual(['fr-FR', 'ru-RU', 'zh-Hans']);
  for (const l of OFFERED) {
    const { context, page } = await fresh(browser, { locale: BROWSER[l.tag], signedOut: true });
    await page.goto('/');
    await expect(html(page)).toHaveAttribute('lang', l.tag);
    await expect(setting(page)).toBeVisible();
    // Its name always ends in English "Language" (never duplicated as "Language · Language"), and "English" is named as it is.
    await expect(setting(page).locator('.lbl')).toHaveText(/^(?:(?!Language$).+ · )?Language$/);
    await expect(option(page, 'en')).toHaveText('English');
    await pick(page, 'en');
    await expect(html(page)).toHaveAttribute('lang', 'en');
    await expect(page.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
    // It stays English across a reload, and the English page has no second label for the setting.
    await page.reload();
    await expect(html(page)).toHaveAttribute('lang', 'en');
    await expect(setting(page).locator('.lbl')).toHaveText('Language');
    await context.close();
  }
});

test('api_012 the first-run page has the setting too', async ({ browser }) => {
  // The page a person meets before any account exists: a context that asks for the setup form (the server shows it
  // only while there is no admin, so the route is mocked to say so, as the page reads it).
  const { context, page } = await fresh(browser, { signedOut: true });
  await page.route('**/api/v1/auth/status', async (route) => {
    const res = await route.fetch();
    await route.fulfill({ response: res, json: { ...(await res.json()), setupRequired: true } });
  });
  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Welcome to Wayline' })).toBeVisible();
  await expect(setting(page)).toBeVisible();
  await context.close();
});

test('api_012 a browser that would not keep the choice says so and the page stays as it is', async ({ browser }) => {
  const { context, page } = await fresh(browser, {
    init: () => {
      const set = Storage.prototype.setItem;
      Storage.prototype.setItem = function (k: string, v: string) {
        if (k === 'wayline.locale') throw new DOMException('the quota has been exceeded', 'QuotaExceededError');
        return set.call(this, k, v);
      };
    },
  });
  await page.goto('/#/settings?tab=account');
  await expect(setting(page)).toBeVisible();
  await page.evaluate(() => ((window as unknown as { same: number }).same = 1));
  await option(page, OFFERED[0].tag).click();
  await expect(page.getByTestId('language-refused')).toHaveText('This browser would not keep the choice, so the language stays as it is.');
  // No reload happened, the language is the same, and the choice made is not marked.
  expect(await page.evaluate(() => (window as unknown as { same?: number }).same)).toBe(1);
  await expect(html(page)).toHaveAttribute('lang', 'en');
  await expect(option(page, 'auto')).toHaveAttribute('aria-pressed', 'true');
  await context.close();
});

// A test pack in this browser (ADR-190): where it is applied it decides the language, so the setting says so and
// cannot be used; where it is paused (the sign-in page) the setting works as anywhere.
test('api_012 with a test language pack in use the setting is disabled and says why', async ({ browser }) => {
  const { context, page } = await fresh(browser);
  const text = JSON.stringify({ settings: [['Settings', 'Réglages']], languageSetting: [['Language', 'Langue']] });
  await page.goto('/?language-setting-test=store');
  const loadedAt = Date.now();
  const record = {
    v: 1, ui: ENTRY, server: { commit: COMMIT }, user: ADMIN.user, loadedAt, expires: loadedAt + 7 * DAY, name: 'fr.json',
    sha: createHash('sha256').update(text).digest('hex'), tag: 'fr', dir: 'ltr', fails: 0, text,
  };
  await page.evaluate(([k, v]) => localStorage.setItem(k, v), [PACK_KEY, JSON.stringify(record)]);
  await page.goto('/#/settings?tab=account');
  // The pack's text is on the page (its heading), under the English banner.
  await expect(page.getByRole('heading', { name: 'Réglages', level: 1 })).toBeVisible();
  await expect(page.getByTestId('devpack-banner')).toBeVisible();
  await expect(setting(page)).toBeVisible();
  // Its name is the pack's word with the English one beside it, in English (a reader of a page in a language they
  // do not know still finds it).
  await expect(setting(page).getByRole('heading')).toHaveText('Langue · Language');
  await expect(setting(page).getByRole('heading').locator('[lang="en"]')).toHaveText('· Language');
  const buttons = setting(page).getByRole('group').getByRole('button');
  await expect(buttons).toHaveCount(2 + OFFERED.length);
  for (const b of await buttons.all()) await expect(b).toBeDisabled();
  await expect(page.getByTestId('language-locked')).toContainText('A test language pack is in use in this browser');
  await expect(setting(page).getByRole('group')).toHaveAccessibleDescription(/A test language pack is in use/);
  // Nothing was stored by looking at it, and a click on a disabled choice does nothing.
  await option(page, 'en').click({ force: true, noWaitAfter: true }).catch(() => {});
  expect(await stored(page)).toBeNull();
  // Remove the pack (the banner's button reloads): the setting is usable again.
  await page.getByTestId('devpack-remove').click();
  await expect(page.getByTestId('devpack-banner')).toHaveCount(0);
  await expect(option(page, 'en')).toBeEnabled();
  await expect(page.getByTestId('language-locked')).toHaveCount(0);
  await context.close();
});

// The pages that reached past the window at 360 px under the pseudo-locale (8-i18n-fit.spec.ts reports them) were
// measured with the real text of each language: of the pages listed there only this one overflowed, in French, where a
// switch's label ("Uniquement ceux apparemment générés automatiquement") was kept on one line wider than its card.
test('api_012 the anomalies page fits at 360 px in French, Russian and Chinese', async ({ browser }) => {
  for (const tag of ['fr-FR', 'ru-RU', 'zh-Hans']) {
    const { context, page } = await fresh(browser, { width: 360 });
    await page.goto(`/?lang=${tag}#/anomalies`);
    await expect(html(page)).toHaveAttribute('lang', tag);
    // The switch that was too wide is the last of the page's switches (the "new domains" list's).
    await expect(page.getByRole('switch').last()).toBeVisible();
    const over = await page.evaluate(async () => {
      await document.fonts.ready;
      for (let i = 0; i < 8; i++) await new Promise<void>((done) => requestAnimationFrame(() => done()));
      return document.documentElement.scrollWidth - document.documentElement.clientWidth;
    });
    expect(over, `${tag}: pixels past the window`).toBe(0);
    await context.close();
  }
});

test('api_012 the setting fits at 360 px in each language, on the sign-in page and in Settings', async ({ browser }) => {
  for (const locale of ['en-US', 'fr-FR', 'ru-RU', 'zh-CN']) {
    for (const where of ['signed-out', 'settings'] as const) {
      const { context, page } = await fresh(browser, { locale, width: 360, signedOut: where === 'signed-out' });
      await page.goto(where === 'settings' ? '/#/settings?tab=account' : '/');
      await expect(setting(page), `${locale} ${where}`).toBeVisible();
      const fit = await page.evaluate(() => {
        const box = document.querySelector('[data-testid="language-setting"]')!.getBoundingClientRect();
        const outside = [...document.querySelectorAll('[data-testid="language-setting"] button')].filter((b) => {
          const r = b.getBoundingClientRect();
          return r.left < box.left - 1 || r.right > box.right + 1;
        }).length;
        return { page: document.documentElement.scrollWidth - document.documentElement.clientWidth, outside, buttons: document.querySelectorAll('[data-testid="language-setting"] button').length };
      });
      expect(fit, `${locale} ${where}`).toEqual({ page: 0, outside: 0, buttons: 2 + OFFERED.length });
      await context.close();
    }
  }
});
