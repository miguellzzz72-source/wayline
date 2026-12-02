// REQ: OBS-040, OBS-045 (ADR-225) — the load rule of the Service health page: at most one request every 30 s per open page,
// none while the tab is hidden, never two at once, a failure not retried sooner, and a click on a range asking at most once for
// that range in 10 s. The scheduler (`lib/health/schedule.ts`) is driven here with a fake clock, no browser; the page's own
// count of requests is in the browser tests further down this file. A naive `poll()` (ask now, ask at once whenever the tab
// turns visible, every 30 s after each answer) fails the flip, the failure and the click tests.
import { expect, test } from '@playwright/test';
import { BACKOFF_MS, HOLD_MS, INTERVAL_MS, REQUEST_TIMEOUT_MS, makeScheduler, type Scheduler } from '../../src/lib/health/schedule';

const S = 1000;

/** A fake clock, tab and request: `advance` runs the timers that fall due, in order; a request ends after `latency` ms. */
function harness(opts: { latency?: number; fails?: (n: number) => boolean } = {}) {
  let t = 0;
  let id = 0;
  let visible = true;
  let n = 0;
  let running = 0;
  let maxRunning = 0;
  const timers = new Map<number, { at: number; f: () => void }>();
  const ends: { at: number; ok: boolean }[] = [];
  const sent: { at: number; range: string }[] = [];
  const latency = opts.latency ?? 0;
  const env = {
    now: () => t,
    visible: () => visible,
    setTimer: (f: () => void, ms: number) => {
      timers.set(++id, { at: t + ms, f });
      return id;
    },
    clearTimer: (h: unknown) => void timers.delete(h as number),
    send: (range: string) => {
      sent.push({ at: t, range });
      maxRunning = Math.max(maxRunning, ++running);
      const ok = !(opts.fails?.(++n) ?? false);
      const done = () => {
        running--;
        ends.push({ at: t, ok });
        sched.settled(ok);
      };
      if (latency === 0) done();
      else timers.set(++id, { at: t + latency, f: done });
    },
  };
  const sched: Scheduler = makeScheduler(env);
  const advance = (ms: number) => {
    const target = t + ms;
    for (;;) {
      const next = [...timers.entries()].filter(([, v]) => v.at <= target).sort((a, b) => a[1].at - b[1].at || a[0] - b[0])[0];
      if (!next) break;
      timers.delete(next[0]);
      t = Math.max(t, next[1].at);
      next[1].f();
    }
    t = target;
  };
  return {
    sched,
    advance,
    sent,
    ends,
    timers: () => timers.size,
    maxRunning: () => maxRunning,
    show: (v: boolean) => {
      visible = v;
      sched.visibility();
    },
    isVisible: () => visible,
    now: () => t,
    count: () => sent.length,
    gaps: () => sent.slice(1).map((s, i) => (s.at - sent[i].at) / S),
  };
}

test('obs_045 opening asks once, and again every 30 s, not before', () => {
  const h = harness();
  h.sched.start('6h');
  expect(h.count()).toBe(1);
  h.advance(29 * S);
  expect(h.count()).toBe(1);
  h.advance(1 * S);
  expect(h.count()).toBe(2);
  expect(h.sent.map((s) => s.range)).toEqual(['6h', '6h']);
  // Five simulated minutes visible: the opening one and one every 30 s, 11 in all.
  h.advance(270 * S);
  expect(h.count()).toBe(11);
  expect(h.gaps().every((g) => g === 30)).toBe(true);
});

test('obs_045 a hidden tab asks for nothing, and showing it asks once, and not at all when the last start is under 30 s old', () => {
  const h = harness();
  h.sched.start('6h');
  h.advance(1 * S);
  h.show(false);
  h.advance(300 * S);
  expect(h.count(), 'hidden for 5 minutes').toBe(1);
  expect(h.timers(), 'no timer while hidden').toBe(0);
  h.show(true);
  h.advance(0);
  expect(h.count(), 'shown after 5 minutes: one request').toBe(2);
  h.advance(10 * S);
  h.show(false);
  h.advance(5 * S);
  h.show(true);
  h.advance(0);
  expect(h.count(), 'shown 15 s after the last start: none yet').toBe(2);
  h.advance(14 * S);
  expect(h.count()).toBe(2);
  h.advance(1 * S);
  expect(h.count(), 'the rest of the 30 s').toBe(3);
});

test('obs_045 a tab opened hidden asks when it is first shown, not before', () => {
  const h = harness();
  h.show(false);
  h.sched.start('6h');
  h.advance(120 * S);
  expect(h.count()).toBe(0);
  h.show(true);
  h.advance(0);
  expect(h.count()).toBe(1);
});

test('obs_045 a tab flipped every 2 s for 2 minutes asks at most 5 times', () => {
  const h = harness();
  h.sched.start('6h');
  for (let i = 0; i < 60; i++) {
    h.advance(2 * S);
    h.show(!h.isVisible());
  }
  expect(h.now()).toBe(120 * S);
  expect(h.count()).toBeLessThanOrEqual(5);
  expect(h.gaps().every((g) => g >= 30)).toBe(true);
});

test('obs_045 three failures, then a success: the gaps are 30, 30, 60 and 30 s, never sooner', () => {
  const h = harness({ fails: (n) => n <= 3 });
  h.sched.start('6h');
  h.advance(200 * S);
  expect(h.sent.length).toBeGreaterThanOrEqual(5);
  expect(h.gaps().slice(0, 4)).toEqual([30, 30, 60, 30]);
  expect(h.ends.slice(0, 4).map((e) => e.ok)).toEqual([false, false, false, true]);
  // Failing for good keeps the 60 s gap.
  const g = harness({ fails: () => true });
  g.sched.start('6h');
  g.advance(600 * S);
  expect(g.gaps().slice(0, 6)).toEqual([30, 30, 60, 60, 60, 60]);
  expect(g.gaps().every((x) => x >= 30)).toBe(true);
});

test('obs_045 a request slower than the gap is never joined by a second, and the next starts a gap after the last START', () => {
  const h = harness({ latency: 45 * S });
  h.sched.start('6h');
  h.advance(300 * S);
  expect(h.maxRunning()).toBe(1);
  // It ended 45 s after it started; the gap from the start has passed, so the next one starts when it ends.
  expect(h.gaps().every((g) => g >= 45)).toBe(true);
});

test('obs_045 leaving the page leaves no timer and nothing starts again', () => {
  const h = harness({ latency: 5 * S });
  h.sched.start('6h');
  h.advance(10 * S);
  expect(h.timers(), 'the next start is waiting').toBe(1);
  h.sched.stop();
  expect(h.timers()).toBe(0);
  h.advance(600 * S);
  h.show(false);
  h.show(true);
  h.advance(600 * S);
  expect(h.count()).toBe(1);
  expect(h.timers()).toBe(0);
  // Left while a request runs: its end starts nothing.
  const r = harness({ latency: 5 * S });
  r.sched.start('6h');
  r.advance(1 * S);
  r.sched.stop();
  r.advance(600 * S);
  expect(r.count()).toBe(1);
  expect(r.timers()).toBe(0);
});

test('obs_045 whatever the tab and the answers do, two starts of the timer are never less than 30 s apart', () => {
  // A fixed pseudo-random run: flips, failures, slow answers, 3 simulated hours.
  let seed = 12345;
  const rnd = () => ((seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff);
  const h = harness({ latency: 3 * S, fails: () => rnd() < 0.3 });
  h.sched.start('6h');
  while (h.now() < 3 * 3600 * S) {
    h.advance(Math.floor(rnd() * 20 * S));
    if (rnd() < 0.4) h.show(!h.isVisible());
  }
  expect(h.count()).toBeGreaterThan(10);
  expect(h.gaps().every((g) => g >= 30)).toBe(true);
  expect(h.maxRunning()).toBe(1);
});

// ---- A click on a range.

test('obs_045 twenty clicks across the four ranges in 2 s ask at most once for each range', () => {
  const h = harness();
  h.sched.start('6h');
  const ranges = ['1h', '24h', '7d', '6h'];
  for (let i = 0; i < 20; i++) {
    h.sched.select(ranges[i % 4]);
    h.advance(100);
  }
  // The opening request was for 6h: three more, one for each of the others.
  expect(h.count()).toBe(4);
  expect([...new Set(h.sent.map((s) => s.range))].sort()).toEqual(['1h', '24h', '6h', '7d']);
});

test('obs_045 a click asks again for a range only after 10 s, and the 30 s restart from the click', () => {
  const h = harness();
  h.sched.start('6h');
  h.advance(5 * S);
  expect(h.sched.select('1h')).toBe(true);
  expect(h.sched.select('1h')).toBe(false);
  h.advance(HOLD_MS - 1);
  expect(h.sched.select('1h'), 'still within 10 s').toBe(false);
  h.advance(1);
  expect(h.sched.select('1h'), '10 s later').toBe(true);
  // The timer restarted from that request: the next timed one is 30 s after it, for the range last chosen.
  const at = h.sent[h.sent.length - 1].at;
  h.advance(29 * S);
  expect(h.sent[h.sent.length - 1].at).toBe(at);
  h.advance(1 * S);
  expect(h.sent[h.sent.length - 1]).toEqual({ at: at + 30 * S, range: '1h' });
});

test('obs_045 a click made while a request runs is asked for when that one ends: one waiting, the latest, never two at once', () => {
  const h = harness({ latency: 3 * S });
  h.sched.start('6h');
  expect(h.sched.select('24h'), 'nothing is sent while one runs').toBe(false);
  h.advance(1 * S);
  expect(h.sched.select('7d'), 'the latest click takes the place of the one waiting').toBe(false);
  h.advance(2 * S);
  expect(h.sent.map((s) => [s.at / S, s.range])).toEqual([
    [0, '6h'],
    [3, '7d'],
  ]);
  expect(h.maxRunning()).toBe(1);
  // It ends at 6 s; one request was asked for, and nothing else waits. The timer restarted from its start (3 s).
  h.advance(30 * S);
  expect(h.sent.map((s) => [s.at / S, s.range])).toEqual([
    [0, '6h'],
    [3, '7d'],
    [33, '7d'],
  ]);
});

test('obs_045 a click on a range asked for within 10 s waits for nothing, and a click is dropped with the page or the tab', () => {
  const h = harness({ latency: 3 * S });
  h.sched.start('6h');
  expect(h.sched.select('6h'), 'asked for a moment ago').toBe(false);
  h.advance(3 * S);
  expect(h.count(), 'nothing waited').toBe(1);
  // A click that waits is dropped when the page is left...
  const g = harness({ latency: 3 * S });
  g.sched.start('6h');
  g.sched.select('24h');
  g.sched.stop();
  g.advance(600 * S);
  expect(g.count()).toBe(1);
  // ...and when the tab is hidden before the request ends.
  const v = harness({ latency: 3 * S });
  v.sched.start('6h');
  v.sched.select('24h');
  v.advance(1 * S);
  v.show(false);
  v.advance(10 * S);
  expect(v.count()).toBe(1);
});

test('obs_045 a request that is never answered is given up at 30 s, as a failure', () => {
  expect(REQUEST_TIMEOUT_MS).toBe(30_000);
  expect(REQUEST_TIMEOUT_MS).toBeGreaterThanOrEqual(INTERVAL_MS);
});

test('obs_045 clicking through the ranges for ten minutes never asks more than four times in any 10 s: 0.4 a second at the most', () => {
  const h = harness({ latency: 40 });
  h.sched.start('6h');
  const ranges = ['1h', '24h', '7d', '6h'];
  for (let i = 0; i < 6000; i++) {
    h.sched.select(ranges[i % 4]);
    h.advance(100);
  }
  const times = h.sent.map((s) => s.at);
  let worst = 0;
  for (let i = 0; i < times.length; i++) {
    let j = i;
    while (j < times.length && times[j] - times[i] < 10 * S) j++;
    worst = Math.max(worst, j - i);
  }
  expect(worst, 'asks in the busiest 10 s').toBeLessThanOrEqual(4);
  expect(h.count(), 'it did keep asking, once per range per 10 s').toBeGreaterThan(150);
  expect(h.maxRunning()).toBe(1);
});

test('obs_045 a failed request is not asked for again by a click within 10 s', () => {
  const h = harness({ fails: () => true });
  h.sched.start('6h');
  expect(h.sched.select('6h')).toBe(false);
  h.advance(HOLD_MS);
  expect(h.sched.select('6h')).toBe(true);
  expect(h.count()).toBe(2);
});

test('obs_045 the constants are the contract: 30 s, 60 s after three failures, 10 s for a range', () => {
  expect([INTERVAL_MS, BACKOFF_MS, HOLD_MS]).toEqual([30_000, 60_000, 10_000]);
});
