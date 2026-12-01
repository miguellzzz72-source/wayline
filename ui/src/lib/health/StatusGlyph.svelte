<script lang="ts">
  // REQ: OBS-040, OBS-015 — a level as a shape AND a colour (circle with a check, triangle with "!", octagon with "×", circle
  // with a dash), the same shapes as the sidebar's health icon, so it reads without colour. `info` and a word this build
  // doesn't know are the neutral circle, never a check mark.
  import Icon from '../components/Icon.svelte';
  import { levelTone, type Tone } from './shape';
  let { level, size = 16, label = '' }: { level: string | Tone; size?: number; label?: string } = $props();
  const tone = $derived(levelTone(level));
  const name = $derived(tone === 'healthy' || tone === 'degraded' || tone === 'severe' ? `health-${tone}` : 'health-unknown');
</script>

<span class="glyph {tone}" role={label ? 'img' : undefined} aria-label={label || undefined} aria-hidden={label ? undefined : 'true'}
  ><Icon {name} {size} /></span
>

<style>
  .glyph {
    display: inline-grid;
    place-items: center;
    flex: none;
    line-height: 0;
  }
  .healthy {
    color: var(--ok);
  }
  .degraded {
    color: var(--warn);
  }
  .severe {
    color: var(--bad);
  }
  .info {
    color: var(--info);
  }
  .unknown {
    color: var(--muted);
  }
</style>
