// REQ: API-012 (ADR-189 amendment) — the language setting's logic, without a browser: a language's own name,
// the list of offered languages with their completion, what a stored choice means, keeping a choice, and the
// reload that follows. The setting on the pages is 9-language-setting.spec.ts; the completion figure itself
// (its arithmetic and the table it is written into) is 7-i18n-check.spec.ts.
import { expect, test } from '@playwright/test';
import type { LocaleTable } from '../../src/lib/i18n';
import { match } from '../../src/lib/i18n/match';
import { ownName } from '../../src/lib/i18n/names';
import { LOCALE_KEY, keep, offeredLanguages, readStored, reload, selection, type Store } from '../../src/lib/i18n/setting';

const row = (offered: boolean, percent: number) => ({ url: '/assets/locales/x.json', dir: 'ltr' as const, offered, percent });
const TABLE: LocaleTable = Object.assign(Object.create(null), {
  'zh-Hans': row(true, 89),
  'fr-FR': row(true, 99),
  'ru-RU': row(true, 88),
  'de-DE': row(false, 12),
});

/** A store that keeps what it is given, or one that refuses it in the way a browser does. */
function memory(initial: Record<string, string> = {}): Store & { data: Record<string, string> } {
  const data = { ...initial };
  return {
    data,
    getItem: (k) => (Object.hasOwn(data, k) ? data[k] : null),
    setItem: (k, v) => void (data[k] = v),
    removeItem: (k) => void delete data[k],
  };
}

test('api_012 a language is named in its own language', () => {
  expect(ownName('en')).toBe('English');
  expect(ownName('fr-FR')).toBe('Français');
  expect(ownName('ru-RU')).toBe('Русский');
  expect(ownName('zh-Hans')).toBe('简体中文');
  // A tag the browser has no name for is the tag itself, and one that is not a tag has no name.
  expect(ownName('qaa')).toBe('qaa');
  expect(ownName('not a tag')).toBeUndefined();
  expect(ownName('')).toBeUndefined();
});

test('api_012 the setting lists the offered languages with their completion, in the order of their tags', () => {
  expect(offeredLanguages(TABLE)).toEqual([
    { tag: 'fr-FR', name: 'Français', percent: 99 },
    { tag: 'ru-RU', name: 'Русский', percent: 88 },
    { tag: 'zh-Hans', name: '简体中文', percent: 89 },
  ]);
  // A language that is shipped and not offered is reachable with `?lang=` only: the setting does not list it.
  expect(offeredLanguages(TABLE).map((l) => l.tag)).not.toContain('de-DE');
  // None offered: nothing to choose, so the setting is not shown.
  expect(offeredLanguages(Object.assign(Object.create(null), { 'fr-FR': row(false, 99) }))).toEqual([]);
  expect(offeredLanguages(Object.create(null))).toEqual([]);
});

test('api_012 a stored choice means the browser, English or an offered language', () => {
  const cases: [string | null, string][] = [
    [null, 'auto'],
    ['', 'auto'],
    ['en', 'en'],
    ['en-GB', 'en'],
    ['fr-FR', 'fr-FR'],
    ['zh-Hans', 'zh-Hans'],
    ['zh-CN', 'zh-Hans'],
    // Traditional Chinese is not Simplified: no catalog answers it, so the browser's list decides.
    ['zh-TW', 'auto'],
    // A language that is not offered, and what is not a tag, mean the same: the browser's list decides. (So does
    // `fr`: the catalog is `fr-FR`, and matching takes a catalog for the requests ADR-189 names, as `main.ts` does.)
    ['fr', 'auto'],
    ['de-DE', 'auto'],
    ['de', 'auto'],
    ['not a tag', 'auto'],
    ['__proto__', 'auto'],
  ];
  for (const [stored, want] of cases) expect(selection(TABLE, stored), JSON.stringify(stored)).toBe(want);
  // A language no longer offered (taken off at a later release) is "the browser's language" in the setting too.
  expect(selection(Object.assign(Object.create(null), { 'fr-FR': row(false, 70) }), 'fr-FR')).toBe('auto');
});

test('api_012 a choice is kept in the browser and a refusal is told', () => {
  const store = memory();
  expect(keep(store, 'fr-FR')).toBe(true);
  expect(store.data).toEqual({ [LOCALE_KEY]: 'fr-FR' });
  expect(readStored(store)).toBe('fr-FR');
  // English is a choice of its own: the browser's list no longer decides.
  expect(keep(store, 'en')).toBe(true);
  expect(store.data).toEqual({ [LOCALE_KEY]: 'en' });
  // The browser's language is no value at all.
  expect(keep(store, 'auto')).toBe(true);
  expect(store.data).toEqual({});
  expect(readStored(store)).toBeNull();
  // Storage that is blocked (it throws), absent, or drops what it is given: not kept, and the page says so.
  const blocked: Store = {
    getItem: () => {
      throw new Error('blocked');
    },
    setItem: () => {
      throw new Error('blocked');
    },
    removeItem: () => {
      throw new Error('blocked');
    },
  };
  expect(keep(blocked, 'fr-FR')).toBe(false);
  expect(readStored(blocked)).toBeNull();
  expect(keep(null, 'fr-FR')).toBe(false);
  expect(readStored(null)).toBeNull();
  const drops: Store = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  expect(keep(drops, 'fr-FR')).toBe(false);
  // A value that cannot be removed is not "the browser's language".
  const stuck: Store = { getItem: () => 'fr-FR', setItem: () => {}, removeItem: () => {} };
  expect(keep(stuck, 'auto')).toBe(false);
});

test('api_012 a catalog named with a region answers requests for that tag, one without answers its whole language', () => {
  // ADR-189's matching, as it is: the setting's list and a browser's first load agree with it. A browser that lists
  // `fr` or `fr-CA` alone is not given a catalog named `fr-FR`; a catalog named `fr` is given to all of them.
  const ask = (tag: string, table: LocaleTable) => match([{ tag, source: 'browser' }], table);
  const regional: LocaleTable = Object.assign(Object.create(null), { 'fr-FR': row(true, 99) });
  expect(ask('fr-FR', regional)).toBe('fr-FR');
  for (const tag of ['fr', 'fr-CA', 'fr-BE', 'fr-CH']) expect(ask(tag, regional), tag).toBe('en');
  const bare: LocaleTable = Object.assign(Object.create(null), { fr: row(true, 99) });
  for (const tag of ['fr', 'fr-FR', 'fr-CA', 'fr-BE', 'fr-CH']) expect(ask(tag, bare), tag).toBe('fr');
  // The three languages of this release: the browser's usual tags for each.
  const three: LocaleTable = TABLE;
  expect(['fr-FR', 'ru-RU', 'zh-CN', 'zh-SG', 'zh-Hans'].map((t) => ask(t, three))).toEqual(['fr-FR', 'ru-RU', 'zh-Hans', 'zh-Hans', 'zh-Hans']);
});

test('api_012 the reload that follows a choice leaves the lang parameter out', () => {
  const at = (href: string) => {
    const calls: string[] = [];
    reload({ href, reload: () => void calls.push('reload'), replace: (u) => void calls.push(`replace ${u}`) });
    return calls;
  };
  // `?lang=` would decide the next load over the choice just made.
  expect(at('http://127.0.0.1:8053/?lang=en-XA#/settings?tab=account')).toEqual(['replace http://127.0.0.1:8053/#/settings?tab=account']);
  expect(at('http://127.0.0.1:8053/?x=1&lang=fr-FR&y=2#/')).toEqual(['replace http://127.0.0.1:8053/?x=1&y=2#/']);
  // Without it, a plain reload; so for an address that is not one.
  expect(at('http://127.0.0.1:8053/#/settings')).toEqual(['reload']);
  expect(at('http://127.0.0.1:8053/?x=1#/')).toEqual(['reload']);
  expect(at('::')).toEqual(['reload']);
});
