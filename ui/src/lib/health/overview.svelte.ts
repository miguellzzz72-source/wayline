// REQ: OBS-040, OBS-045 (ADR-225) — the Service health page's one reader of `GET /api/v1/health/overview`. It holds the newest
// answer for each range (a click on a range shows the one it holds at once), says when the last one arrived and how many
// requests in a row failed, and starts a request only when `schedule.ts` allows it: one when the page opens, one 30 s after
// the last START, none while the tab is hidden, never two at once, a failure not retried sooner, a range click at most
// once per range in 10 s (one click made while a request runs waits for it), and a request not answered in 30 s given up as a
// failure. Nothing here is shared: leaving the page clears every timer and listener, and ends a request that is running.
import { api, type S } from '../api';
import { REQUEST_TIMEOUT_MS, makeScheduler, type Scheduler } from './schedule';
import { readAnswer, type Answer, type Range } from './shape';

/** What one request gives: the answer as the server sent it. `signal` ends the request (a timeout, or the page left). */
export type Fetch = (range: string, signal?: AbortSignal) => Promise<unknown>;

/** A request that was given up after `REQUEST_TIMEOUT_MS`. */
export class TimedOut extends Error {}

/** A request that worked but whose answer is not an overview (no verdict, no signals). */
export class UnreadableAnswer extends Error {}

export class OverviewStore {
  /** The range the page shows. */
  range = $state<Range>('6h');
  /** The newest answer for each range, with the monotonic time it arrived. */
  held = $state.raw<Partial<Record<Range, { at: number; answer: Answer }>>>({});
  /** The last request's failure, until one works. */
  error = $state.raw<unknown>(null);
  /** Requests in a row that failed (0 after one that worked). */
  failures = $state(0);
  /** Whether a request is on its way. */
  loading = $state(false);
  /** The level and the sentence of the answer that changed the level: set when it changes between two answers, never for the first. */
  announced = $state.raw<{ level: string; headline: S['Coded'] } | null>(null);

  private level: string | null = null;
  private sched: Scheduler | null = null;
  private live = false;
  private fetchOne: Fetch;
  private clock: () => number;

  private ending: AbortController | null = null;

  constructor(range: Range, fetchOne: Fetch = (r, signal) => api.healthOverview(r, signal), clock: () => number = () => performance.now()) {
    this.range = range;
    this.fetchOne = fetchOne;
    this.clock = clock;
  }

  /** Two requests in a row failed: the answer on screen is not being refreshed. */
  get stale(): boolean {
    return this.failures >= 2;
  }

  /**
   * The newest answer held, of any range: the verdict and the five signals are read from it, so a range that is not held yet
   * leaves them on screen (they are the same for every range; the range changes only the evidence under them).
   */
  get newest(): { at: number; answer: Answer } | null {
    let best: { at: number; answer: Answer } | null = null;
    for (const h of Object.values(this.held)) if (h && (best === null || h.at > best.at)) best = h;
    return best;
  }

  /** Opens the page's reader: the first request now, then the schedule. Returns what leaves the page clean (every timer and listener). */
  open(): () => void {
    this.live = true;
    const sched = makeScheduler({
      now: this.clock,
      visible: () => document.visibilityState === 'visible',
      setTimer: (f, ms) => setTimeout(f, ms),
      clearTimer: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
      send: (range) => void this.request(range as Range),
    });
    this.sched = sched;
    const onVisibility = () => sched.visibility();
    document.addEventListener('visibilitychange', onVisibility);
    sched.start(this.range);
    return () => {
      this.live = false;
      document.removeEventListener('visibilitychange', onVisibility);
      sched.stop();
      this.sched = null;
      this.ending?.abort();
      this.ending = null;
    };
  }

  /** The page shows another range: from memory when it has it, and a request now unless that range was asked for within 10 s. */
  show(range: Range): void {
    this.range = range;
    this.sched?.select(range);
  }

  private async request(range: Range): Promise<void> {
    this.loading = true;
    let answer: Answer | null = null;
    let failure: unknown = null;
    // Not answered in time: the request is ended and counts as a failure, so one that never ends cannot stop the page asking.
    const ctl = new AbortController();
    this.ending = ctl;
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      ctl.abort();
    }, REQUEST_TIMEOUT_MS);
    const over = new Promise<never>((_, reject) => ctl.signal.addEventListener('abort', () => reject(timedOut ? new TimedOut() : new Error('ended')), { once: true }));
    try {
      answer = readAnswer(await Promise.race([this.fetchOne(range, ctl.signal), over]));
      if (!answer) failure = new UnreadableAnswer();
    } catch (e) {
      failure = e;
    } finally {
      clearTimeout(timer);
      if (this.ending === ctl) this.ending = null;
    }
    // The page was left while this ran: nothing of it is kept.
    if (!this.live) return;
    this.loading = false;
    if (answer) {
      this.held = { ...this.held, [range]: { at: this.clock(), answer } };
      this.error = null;
      this.failures = 0;
      const status = answer.common.status;
      if (this.level !== null && this.level !== status.level) this.announced = { level: status.level, headline: status.headline };
      this.level = status.level;
      this.sched?.settled(true);
    } else {
      this.error = failure;
      this.failures += 1;
      this.sched?.settled(false);
    }
  }
}
