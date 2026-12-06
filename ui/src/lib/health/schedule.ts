// REQ: OBS-040, OBS-045 (ADR-225) — when the Service health page may ask for its overview. The page must never add load beyond
// one request every 30 s per open page: none while the tab is hidden, never two at once, a failure is not retried sooner, and
// a click on a time range asks at most once for each range in 10 s (a click made while a request runs is asked for when it ends:
// one waiting, the latest, never a queue; four ranges at 10 s each make 0.4 requests a second at the most). This is pure: the clock, the tab's visibility, the timers and
// the request itself are passed in, so a test drives it with a fake clock. The page's own code (`overview.svelte.ts`) is the
// only caller. (`lib/poll.ts` is not used: its `visibilitychange` handler asks at once, so a tab flipped every few seconds
// would ask every few seconds.)

/** The time between the starts of two requests. */
export const INTERVAL_MS = 30_000;
/** The same, after three failures in a row (until one request works). */
export const BACKOFF_MS = 60_000;
/** A range that was asked for within this is not asked for again by a click on it. */
export const HOLD_MS = 10_000;
/** Failures in a row after which the gap is `BACKOFF_MS`. */
export const BACKOFF_AFTER = 3;
/** A request not answered by then is given up as a failure (the caller aborts it), so one that never ends cannot stop the page. */
export const REQUEST_TIMEOUT_MS = 30_000;

export interface Env {
  /** A monotonic clock, in milliseconds (never the wall clock: a clock set back would hold the next request for as long). */
  now(): number;
  /** Whether the tab is visible. */
  visible(): boolean;
  setTimer(f: () => void, ms: number): unknown;
  clearTimer(handle: unknown): void;
  /** Starts one request for a range. The caller tells the scheduler how it ended with `settled`. */
  send(range: string): void;
}

export interface Scheduler {
  /** The page opened: one request now (if the tab is visible, else when it is), then one every 30 s. */
  start(range: string): void;
  /** The page was left: every timer is cleared and nothing starts again. */
  stop(): void;
  /** The tab was hidden or shown. Showing it asks at once only if the last start is 30 s old or more, else it waits the rest. */
  visibility(): void;
  /** A click on a range: asks for it now, once, unless it was asked for within `HOLD_MS`. While a request runs the click waits
   * for it to end (one place, the latest click takes it) and is then asked for, unless its range was asked for meanwhile; the
   * tab being hidden or the page left drops it. Returns whether a request was sent now. The 30 s timer restarts from a request. */
  select(range: string): boolean;
  /** The request ended: well (`true`) or not. */
  settled(ok: boolean): void;
}

export function makeScheduler(env: Env): Scheduler {
  let range = '';
  let stopped = true;
  let inflight = false;
  let last: number | null = null;
  let failures = 0;
  let timer: unknown = null;
  /** The range of a click made while a request ran: asked for when that one ends. */
  let waiting: string | null = null;
  const startedAt = new Map<string, number>();

  const gap = () => (failures >= BACKOFF_AFTER ? BACKOFF_MS : INTERVAL_MS);
  const clear = () => {
    if (timer !== null) env.clearTimer(timer);
    timer = null;
  };
  const fire = () => {
    clear();
    inflight = true;
    last = env.now();
    startedAt.set(range, last);
    env.send(range);
  };
  /** Waits for the next start: the gap after the last one, from its start, whatever it took to end. */
  const arm = () => {
    clear();
    if (stopped || inflight || !env.visible()) return;
    const wait = last === null ? 0 : Math.max(0, last + gap() - env.now());
    timer = env.setTimer(() => {
      timer = null;
      if (!stopped && !inflight && env.visible()) fire();
    }, wait);
  };

  return {
    start(r) {
      stopped = false;
      inflight = false;
      last = null;
      failures = 0;
      range = r;
      waiting = null;
      startedAt.clear();
      if (env.visible()) fire();
    },
    stop() {
      stopped = true;
      waiting = null;
      clear();
    },
    visibility() {
      if (stopped) return;
      // Hidden: no timer. Shown: the rest of the gap (none when the last start is old enough).
      arm();
    },
    select(r) {
      range = r;
      if (stopped || !env.visible()) return false;
      const at = startedAt.get(r);
      if (at !== undefined && env.now() - at < HOLD_MS) return false;
      if (inflight) {
        waiting = r;
        return false;
      }
      fire();
      return true;
    },
    settled(ok) {
      if (stopped) return;
      inflight = false;
      failures = ok ? 0 : failures + 1;
      const next = waiting;
      waiting = null;
      if (next !== null && next === range && env.visible()) {
        const at = startedAt.get(next);
        if (at === undefined || env.now() - at >= HOLD_MS) {
          fire();
          return;
        }
      }
      arm();
    },
  };
}
