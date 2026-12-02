<script lang="ts">
  // REQ: OBS-015 (ADR-104) — one icon for how Wayline is doing, next to the project links:
  // a circle with a check (healthy, quiet), a triangle with "!" (degraded), an octagon with "×"
  // (severe). The shape changes with the color, so it reads without color too. Clicking lists
  // the reasons, each with its node and where to look.
  import { health } from '../health.svelte';
  import { appLink } from '../routes';
  import { dateTime } from '../format';
  import Icon from './Icon.svelte';
  import { own, tr } from '../i18n';
  import T from '../i18n/T.svelte';
  // REQ: API-012 — the counts are lengths (never negative): tn() gives the ternaries' English.
  const { t, tn } = tr('healthIcon');

  let open = $state(false);
  let wrap = $state<HTMLElement | undefined>();
  let panel = $state<HTMLElement | undefined>();
  // The sidebar scrolls, is 72 px wide at medium widths, and is its own stacking context
  // (sticky), so the panel lives in <body>, fixed to the viewport just above the button.
  function portal(node: HTMLElement) {
    document.body.appendChild(node);
    return {
      destroy() {
        node.remove();
      },
    };
  }
  let pos = $state({ left: 0, bottom: 0 });
  function toggle() {
    open = !open;
    const r = wrap?.getBoundingClientRect();
    if (open && r) {
      pos = {
        left: Math.max(8, Math.min(r.left, window.innerWidth - 336)),
        bottom: window.innerHeight - r.top + 6,
      };
    }
  }
  const h = $derived(health.value);
  const level = $derived(h?.level ?? 'healthy');
  const words: Record<string, string> = {
    healthy: t('Healthy'),
    degraded: t('Degraded'),
    severe: t('Severe'),
  };
  /** The level comes from the server: read with `Object.hasOwn` (one the UI doesn't know shows as it is). */
  const word = (l: string) => own(words, l);
  // The button's label lowercases the level's word, as it always did (one message for every level).
  const label = $derived(
    h === null
      ? t('Health: checking…')
      : level === 'healthy'
        ? t('Health: everything is working')
        : tn('Health: {level} ({n} reason)', 'Health: {level} ({n} reasons)', h.reasons.length, { level: word(level)?.toLowerCase() ?? level, n: h.reasons.length }),
  );

  function outside(e: MouseEvent) {
    const t = e.target as Node;
    if (open && wrap && !wrap.contains(t) && !panel?.contains(t)) open = false;
  }
  function key(e: KeyboardEvent) {
    if (open && e.key === 'Escape') open = false;
  }
</script>

<span class="health" bind:this={wrap}>
  <button
    class="health-btn {level}"
    aria-label={label}
    title={label}
    aria-expanded={open}
    aria-haspopup="dialog"
    data-testid="health-icon"
    data-level={level}
    onclick={toggle}><Icon name={`health-${level}`} size={18} /></button
  >
  {#if open}
    <div class="panel" role="dialog" aria-label={t('Health')} data-testid="health-panel" bind:this={panel} use:portal style:left={`${pos.left}px`} style:bottom={`${pos.bottom}px`}>
      <p class="head"><span class="badge {level === 'healthy' ? 'ok' : level === 'severe' ? 'bad' : 'warn'}">{word(level) ?? level}</span></p>
      {#if h === null}
        <p class="small muted">{t('Checking…')}</p>
      {:else if h.reasons.length === 0}
        <p class="small">{t('Every upstream answers, every node serves and is in sync, and nothing is rate-limited.')}</p>
      {:else}
        <ul>
          {#each h.reasons as r, i (i)}
            {@const link = appLink(r.link)}
            <li class={r.level}>
              <span class="small">{#if r.node}<strong>{r.node}</strong>: {/if}{r.summary}</span>
              {#if link}<a class="small" href={link} onclick={() => (open = false)}>{t('Look')}</a>{/if}
            </li>
          {/each}
        </ul>
      {/if}
      {#if h?.maintenance?.length}
        <!-- REQ: OPS-010 — nodes in maintenance are left out of the level; say so. -->
        <p class="small" data-testid="health-maintenance">
          {tn('{n} node in maintenance:', '{n} nodes in maintenance:', h.maintenance.length, { n: h.maintenance.length })}
          {#each h.maintenance as m, i (i)}{i ? '; ' : ''}<T ctx="healthIcon" msg={'<strong>{node}</strong> until {until} ({reason})'} params={{ node: m.node, until: dateTime(Date.parse(m.until) / 1000), reason: m.reason }}
              >{#snippet strong(x: string)}<strong>{x}</strong>{/snippet}</T
            >{/each}
        </p>
      {/if}
      {#if h && h.missingNodes && h.missingNodes.length > 0}
        <p class="small muted">{t("Didn't answer: {nodes}", { nodes: h.missingNodes.join(', ') })}</p>
      {/if}
      {#if h?.checkedAt}<p class="small muted">{t('Checked {when}', { when: dateTime(Date.parse(h.checkedAt) / 1000) })}</p>{/if}
      <!-- REQ: OBS-040 — the page that puts the verdict, its evidence and what changed in one place. -->
      <p class="small"><a href="#/health" data-testid="health-open-page" onclick={() => (open = false)}>{t('Open Service health')}</a></p>
    </div>
  {/if}
</span>

<svelte:window onclick={outside} onkeydown={key} />

<style>
  .health {
    position: relative;
    display: inline-flex;
  }
  .health-btn {
    display: grid;
    place-items: center;
    width: 34px;
    height: 34px;
    padding: 0;
    border: 0;
    border-radius: 8px;
    background: none;
    color: var(--side-muted);
    cursor: pointer;
  }
  .health-btn:hover,
  .health-btn:focus-visible {
    background: var(--side-hover);
    color: var(--side-text);
  }
  .health-btn.degraded {
    color: var(--warn);
  }
  .health-btn.severe {
    color: var(--bad);
  }
  .panel {
    position: fixed;
    z-index: 40;
    width: min(320px, calc(100vw - 16px));
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--surface);
    color: var(--text);
    border: 1px solid var(--border);
    box-shadow: var(--shadow, 0 4px 16px rgb(0 0 0 / 15%));
  }
  .panel p {
    margin: 0 0 6px;
  }
  .panel ul {
    margin: 0 0 6px;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 6px;
  }
  .panel li {
    display: flex;
    gap: 8px;
    align-items: baseline;
    justify-content: space-between;
    padding-left: 8px;
    border-left: 3px solid var(--warn);
  }
  .panel li.severe {
    border-left-color: var(--bad);
  }
</style>
