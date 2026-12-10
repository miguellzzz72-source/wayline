// REQ: API-004 (issue #193, ADR-263) — what keeps the sign-in page's automatic start from ever becoming a loop.
//
// The page may send the browser to the provider once (`Login.svelte`). Two marks in this browser decide whether it
// may, and both fail closed: a browser that cannot keep them never starts by itself.
//
//   - `tried`, in `sessionStorage` (this tab): the time of the last automatic start. For `PAUSE_MS` after it, this tab
//     starts nothing by itself, whatever the server says about who is signed in. It is never cleared by an answer that
//     names a user: with one name over several nodes that do not share sessions, a node can say "signed in" and the next
//     call be refused by another, and clearing the mark then would send the browser round again at the speed of the
//     provider. The window is the sign-in flow's own lifetime on the server (10 minutes).
//   - `held`, in `localStorage` (every tab): set by every deliberate sign-out, so that the next visit waits for a
//     click, in this tab and in the others, until a sign-in succeeds.

const TRIED = 'wayline.autoTried';
const HELD = 'wayline.signedOut';
const PROBE = 'wayline.autoProbe';

/** How long an automatic start holds off the next one in the same tab: 10 minutes, the server's flow lifetime. */
export const PAUSE_MS = 10 * 60_000;

/** The storage, when it keeps what is written to it: a value is written, read back and removed, all inside one `try`
 * (reaching the storage can throw too: blocked cookies, a sandbox). */
function working(which: () => Storage): Storage | null {
  try {
    const s = which();
    s.setItem(PROBE, '1');
    const kept = s.getItem(PROBE) === '1';
    s.removeItem(PROBE);
    return kept ? s : null;
  } catch {
    return null;
  }
}

export type Gate = {
  /** Both storages keep what is written to them. Without that, nothing starts by itself. */
  usable: boolean;
  /** A deliberate sign-out is waiting for the next sign-in. */
  held: boolean;
  /** This tab started a sign-in by itself in the last `PAUSE_MS`. */
  tried: boolean;
};

/** What this browser says about starting by itself now (`now`: milliseconds). A mark that cannot be read, or that is not
 * a time, counts as set. */
export function readGate(now: number): Gate {
  const local = working(() => localStorage);
  const tab = working(() => sessionStorage);
  if (!local || !tab) return { usable: false, held: true, tried: true };
  let held = true;
  let tried = true;
  try {
    held = local.getItem(HELD) !== null;
    const at = tab.getItem(TRIED);
    // A time far ahead of now (a clock that was set back) is no reason to wait for it.
    tried = at !== null && !(Math.abs(now - Number(at)) >= PAUSE_MS);
  } catch {
    // Read failed: both stay set.
  }
  return { usable: true, held, tried };
}

/** Notes the automatic start, before the page leaves. False when the note could not be kept (nothing then starts). */
export function markTried(now: number): boolean {
  try {
    sessionStorage.setItem(TRIED, String(now));
    return sessionStorage.getItem(TRIED) === String(now);
  } catch {
    return false;
  }
}

/** A deliberate sign-out: the next visit waits for a click, in every tab. Called before anything that can fail. */
export function markHeld(): void {
  try {
    localStorage.setItem(HELD, '1');
  } catch {
    // Nothing kept: a browser that cannot keep it does not start by itself either (`readGate`).
  }
}

/** A sign-in succeeded: automatic start may happen again after the next sign-out or session end. */
export function clearHeld(): void {
  try {
    localStorage.removeItem(HELD);
  } catch {
    // As above.
  }
}
