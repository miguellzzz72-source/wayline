<script lang="ts">
  // REQ: OBS-040 — the time axis under a node's history strips: round local times (every 15 min up to every 2 days), as many as
  // fit at about 80 px apart, and "now" at the right edge. Built for the node strips: no node has runs until the markers that record them are written.
  import { clock, monthDay } from '../format';
  import { tr } from '../i18n';
  const { t } = tr('stripAxis');

  let { from, to }: { from: number; to: number } = $props();
  let width = $state(0);
  const STEPS = [900, 1800, 3600, 7200, 10800, 21600, 43200, 86400, 172800];
  const ticks = $derived.by(() => {
    const span = Math.max(1, to - from);
    const fit = Math.max(1, Math.floor((width || 300) / 80));
    const step = STEPS.find((s) => span / s <= fit) ?? STEPS[STEPS.length - 1];
    // Round in local time, so a 6-hour step lands on 6 AM, noon, 6 PM.
    const off = new Date(from * 1000).getTimezoneOffset() * 60;
    const out: { x: number; pct: number }[] = [];
    // Keep a label's half-width (about 35 px) clear of each edge, and room for "now" at the end.
    const edge = (40 / (width || 300)) * 100;
    for (let x = Math.ceil((from - off) / step) * step + off; x < to; x += step) {
      const pct = ((x - from) / span) * 100;
      if (pct > edge && pct < 100 - 2.2 * edge) out.push({ x, pct });
    }
    return { list: out, days: step >= 86400 };
  });
</script>

<div class="axis" bind:clientWidth={width} aria-hidden="true">
  {#each ticks.list as k (k.x)}
    <span style:inset-inline-start={`${k.pct}%`}>{ticks.days ? monthDay(k.x) : clock(k.x)}</span>
  {/each}
  <span class="now">{t('now')}</span>
</div>

<style>
  .axis {
    position: relative;
    height: 16px;
    font-size: 11px;
    color: var(--muted);
  }
  span {
    position: absolute;
    top: 2px;
    transform: translateX(-50%);
    white-space: nowrap;
  }
  :global([dir='rtl']) span {
    transform: translateX(50%);
  }
  span::before {
    content: '';
    position: absolute;
    inset-inline-start: 50%;
    top: -4px;
    height: 3px;
    border-inline-start: 1px solid var(--border);
  }
  .now {
    inset-inline-end: 0;
    transform: none;
  }
  .now::before {
    inset-inline-start: auto;
    inset-inline-end: 0;
  }
</style>
