<script lang="ts">
  // REQ: OBS-040 — one node's state over the range, as a thin strip. Calm when all is well (a pale band); trouble stands out by
  // colour AND texture (solid, stripes, hatch), and the strip's label says the same in words for screen readers. The page draws
  // a strip only for a node whose `runs` hold something (the change markers that record them): until those are written, none.
  import { clock, duration } from '../format';
  import { own, tr } from '../i18n';
  import { stateWord } from './says';
  const { t } = tr('stateStrip');

  type Run = { fromUnixSeconds: number; toUnixSeconds: number; state: string };
  let { runs, from, to, name }: { runs: readonly Run[]; from: number; to: number; name: string } = $props();

  /** The look of each state the server names; any other state is the hatch (nothing is known). */
  const LOOK: Record<string, string> = { answering: 'up', reachable: 'up', not_answering: 'down', no_contact: 'slow', maintenance: 'maintenance', unreachable: 'nodata', left: 'nodata' };
  const span = $derived(Math.max(1, to - from));
  const shown = $derived(
    runs
      .filter((r) => r.toUnixSeconds > from && r.fromUnixSeconds < to)
      .map((r) => {
        const a = Math.max(r.fromUnixSeconds, from);
        const b = Math.min(r.toUnixSeconds, to);
        return { ...r, a, b, start: ((a - from) / span) * 100, width: ((b - a) / span) * 100, look: own(LOOK, r.state) ?? 'nodata' };
      }),
  );
  const trouble = $derived(shown.filter((r) => r.look !== 'up'));
  const summary = $derived(
    trouble.length === 0
      ? t('{name}: answering the whole range', { name })
      : t('{name}: {periods}', {
          name,
          periods: trouble.map((r) => t('{state} {from}–{to} ({len})', { state: stateWord(r.state), from: clock(r.a), to: clock(r.b), len: duration(r.b - r.a) })).join('; '),
        }),
  );
</script>

<div class="strip" role="img" aria-label={summary}>
  {#each shown as r, i (i)}
    <span
      class="run {r.look}"
      style:inset-inline-start={`${r.start}%`}
      style:width={r.look === 'up' ? `${r.width}%` : `max(3px, ${r.width}%)`}
      title={t('{from}–{to}: {state} ({len})', { from: clock(r.a), to: clock(r.b), state: stateWord(r.state), len: duration(r.b - r.a) })}
    ></span>
  {/each}
</div>

<style>
  .strip {
    position: relative;
    height: 14px;
    border-radius: 4px;
    overflow: hidden;
    background: var(--surface-2);
  }
  .run {
    position: absolute;
    top: 0;
    bottom: 0;
  }
  .up {
    background: color-mix(in srgb, var(--ok) 26%, var(--surface-2));
  }
  .slow {
    background: repeating-linear-gradient(135deg, var(--warn) 0 3px, color-mix(in srgb, var(--warn) 40%, var(--surface)) 3px 6px);
  }
  .down {
    background: var(--bad);
  }
  .nodata {
    background: repeating-linear-gradient(135deg, color-mix(in srgb, var(--hm-hatch) 70%, transparent) 0 1px, transparent 1px 5px);
  }
  .maintenance {
    background: color-mix(in srgb, var(--info) 45%, var(--surface-2));
  }
</style>
