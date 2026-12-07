// REQ: OBS-003, API-005 (ADR-244, GitHub issue #161) — browser-persisted display timezone for the
// query log. Empty string means the browser's local timezone; otherwise an IANA timezone name
// such as "UTC" or "Europe/Amsterdam".

const STORAGE_KEY = 'wayline.tz';

/** Whether `tz` is a valid IANA timezone name recognized by this browser's Intl runtime. */
export function isValidTimeZone(tz: string): boolean {
  if (!tz) return true;
  try {
    new Intl.DateTimeFormat(undefined, { timeZone: tz });
    return true;
  } catch {
    return false;
  }
}

function readStored(): string {
  try {
    const v = localStorage.getItem(STORAGE_KEY) ?? '';
    return isValidTimeZone(v) ? v : '';
  } catch {
    return '';
  }
}

export const displayTz = $state<{ value: string }>({ value: readStored() });

export function setDisplayTz(tz: string): void {
  const next = tz.trim();
  if (!isValidTimeZone(next)) return;
  displayTz.value = next;
  try {
    if (next) localStorage.setItem(STORAGE_KEY, next);
    else localStorage.removeItem(STORAGE_KEY);
  } catch {
    // private browsing / disabled storage
  }
}

/** The browser's own resolved IANA timezone name (e.g. "America/New_York"), or "local". */
export function browserTz(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'local';
  } catch {
    return 'local';
  }
}

/** All IANA timezones supported by the browser (excluding UTC, which is listed separately). */
export function ianaTimeZones(): string[] {
  try {
    const fn = (Intl as unknown as { supportedValuesOf?: (k: string) => string[] }).supportedValuesOf;
    if (typeof fn === 'function') {
      return fn('timeZone').filter((z) => z !== 'UTC' && z !== 'Etc/UTC');
    }
  } catch {
    // older runtime fallback
  }
  return [];
}
