// REQ: OBS-003, API-005 (ADR-244, GitHub issue #161) — browser-persisted display timezone for the
// query log. Empty string means the browser's local timezone; otherwise an IANA timezone name
// such as "UTC" or "Europe/Amsterdam".
import { browserTz, ianaTimeZones, isValidTimeZone } from './format';

const STORAGE_KEY = 'wayline.tz';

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

export { browserTz, ianaTimeZones, isValidTimeZone };
