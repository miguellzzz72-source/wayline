// REQ: API-012 (ADR-189) — what the language setting knows: the languages the build offers (the table
// `main.ts` hands over, from the generated `locales.gen.ts`), what the stored choice means, and how a
// choice is kept. The choice lives in this browser only (`wayline.locale`, like the theme): no server
// state, no request. Its imports name no file of the page, so the tests load it as it is.
import type { LocaleTable } from './index';
import { canonical, match } from './match';
import { ownName } from './names';

/** The browser storage key of the language choice. `main.ts` reads it before the page is drawn: a language's
 * tag, `en` for English, or nothing for "the browser's language". */
export const LOCALE_KEY = 'wayline.locale';

/** The build's table of languages, set by `main.ts` before the page is drawn (the table's file is imported by
 * the entry module only: the build checks that the entry holds the template's address). */
export const languages: { table: LocaleTable } = { table: Object.freeze(Object.create(null)) };

/** One offered language as the setting lists it: its tag, its own name, and its completion (a whole percent,
 * rounded down by the build). */
export type Offered = { readonly tag: string; readonly name: string; readonly percent: number };

const cmp = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

/** The languages other than English the build offers, in the order of their tags, each by its own name. Empty
 * when none is offered: the setting is then not shown at all. */
export function offeredLanguages(table: LocaleTable): Offered[] {
  return Object.entries(table)
    .filter(([, e]) => e.offered)
    .sort(([a], [b]) => cmp(a, b))
    .map(([tag, e]) => ({ tag, name: ownName(tag) ?? tag, percent: e.percent }));
}

/** What a stored value means: `auto` (nothing stored, or a value no offered language answers to: the browser's
 * languages decide, as `main.ts` reads it), `en`, or the tag of an offered language. */
export function selection(table: LocaleTable, stored: string | null): string {
  if (!stored) return 'auto';
  const tag = canonical(stored);
  if (!tag) return 'auto';
  if (new Intl.Locale(tag).language === 'en') return 'en';
  const pick = match([{ tag, source: 'stored' }], table);
  return pick === 'en' ? 'auto' : pick;
}

/** The part of the browser's storage the setting uses. */
export type Store = Pick<Storage, 'getItem' | 'setItem' | 'removeItem'>;

/** The browser's local storage, or null where it is blocked. */
export function localStore(): Store | null {
  try {
    return localStorage;
  } catch {
    return null;
  }
}

/** The stored choice, or null (none, or storage blocked). */
export function readStored(store: Store | null): string | null {
  try {
    return store?.getItem(LOCALE_KEY) ?? null;
  } catch {
    return null;
  }
}

/** Keeps a choice: `auto` removes it, anything else is stored. False when the browser would not keep it (storage
 * blocked or full): the page must then say so and not reload, since the reload would change nothing. */
export function keep(store: Store | null, choice: string): boolean {
  if (!store) return false;
  try {
    if (choice === 'auto') store.removeItem(LOCALE_KEY);
    else store.setItem(LOCALE_KEY, choice);
    return (store.getItem(LOCALE_KEY) ?? 'auto') === choice;
  } catch {
    return false;
  }
}

/** Reloads the page for a new choice. A `?lang=` in the address would decide the next load over the choice just
 * made (it applies to one page load, ADR-189), so the reload goes to the same address without it. */
export function reload(loc: Pick<Location, 'href' | 'reload' | 'replace'>): void {
  try {
    const url = new URL(loc.href);
    if (url.searchParams.has('lang')) {
      url.searchParams.delete('lang');
      loc.replace(url.toString());
      return;
    }
  } catch {
    // An address that is not one: a plain reload.
  }
  loc.reload();
}
