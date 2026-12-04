<!-- REQ: API-012 (ADR-189 amendment) — the language setting: the browser's language (the stored choice removed),
  English, and each offered language by its own name with its completion ("Français · 99%"). It is a card under
  Settings → Account (both detail views) and a line under the sign-in and first-run forms, where a reader who
  cannot read the page must still find it. Shown only when a language other than English is offered. A choice is
  kept in this browser (`wayline.locale`) and the page reloads; a browser that would not keep it is told so.
  While a test language pack is applied to this page the pack decides the language, so the choices are
  disabled, with a sentence that says why. -->
<script lang="ts">
  import { pct } from '../format';
  import { tr } from '../i18n';
  import { devpack } from '../i18n/devpack';
  import { ownName } from '../i18n/names';
  import { keep, languages, localStore, offeredLanguages, readStored, reload, selection } from '../i18n/setting';
  const { t, english } = tr('languageSetting');
  // A page the reader cannot read still names the setting in English beside the page's own word for it (unless that
  // word is the English one: a page in a language whose pack has not translated it yet).
  const label = t('Language');
  const withEnglish = !english && label !== 'Language';

  let { variant = 'card' }: { variant?: 'card' | 'inline' } = $props();
  const uid = $props.id();

  const list = offeredLanguages(languages.table);
  const store = localStore();
  // What the stored choice means now: `auto`, `en`, or an offered language's tag.
  let chosen = $state(selection(languages.table, readStored(store)));
  let refused = $state(false);
  // The pack applied to this page decides its language until it is removed (ADR-190): nothing to choose meanwhile.
  const locked = devpack.applied;

  function choose(value: string) {
    if (locked || (value === chosen && !new URLSearchParams(location.search).has('lang'))) return;
    if (!keep(store, value)) {
      refused = true;
      return;
    }
    chosen = value;
    refused = false;
    reload(location);
  }
</script>

{#snippet name()}
  {label}{#if withEnglish}{' '}<span class="en" lang="en" translate="no">· Language</span>{/if}
{/snippet}

{#snippet control()}
  <div class="options" role="group" aria-labelledby="{uid}-label" aria-describedby={locked ? `${uid}-locked` : undefined}>
    <button type="button" aria-pressed={chosen === 'auto'} disabled={locked} onclick={() => choose('auto')} data-testid="language-auto">{t("Browser's language")}</button>
    <button type="button" aria-pressed={chosen === 'en'} disabled={locked} onclick={() => choose('en')} data-testid="language-en"><span lang="en" translate="no">{ownName('en')}</span></button>
    {#each list as l (l.tag)}
      <button type="button" aria-pressed={chosen === l.tag} disabled={locked} onclick={() => choose(l.tag)} data-testid="language-{l.tag}">
        <span lang={l.tag} translate="no">{l.name}</span> <span class="share">· {pct(l.percent, 0)}</span>
      </button>
    {/each}
  </div>
  {#if locked}
    <p class="notice warn" id="{uid}-locked" data-testid="language-locked">
      {t('A test language pack is in use in this browser, so it decides the language of these pages. Remove it under "Test a language pack" to choose a language here.')}
    </p>
  {/if}
  {#if refused}
    <p class="notice warn" role="status" data-testid="language-refused">{t('This browser would not keep the choice, so the language stays as it is.')}</p>
  {/if}
  <p class="muted small" data-testid="language-note">
    {t("The in-app help and the server's own messages stay in English.")}
    {t('Choosing a language reloads this page.')}
  </p>
{/snippet}

{#if list.length}
  {#if variant === 'card'}
    <section class="card stack-card" data-testid="language-setting">
      <h2 id="{uid}-label">{@render name()}</h2>
      {@render control()}
    </section>
  {:else}
    <div class="inline" data-testid="language-setting">
      <span class="lbl" id="{uid}-label">{@render name()}</span>
      {@render control()}
    </div>
  {/if}
{/if}

<style>
  .options {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 8px 0;
  }
  .options button {
    min-height: 32px;
    padding: 4px 12px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--surface);
    color: var(--text);
  }
  .options button[aria-pressed='true'] {
    border-color: var(--accent);
    background: var(--surface-2);
    box-shadow: inset 0 0 0 1px var(--accent);
    font-weight: 600;
  }
  .options button:disabled {
    opacity: 0.6;
  }
  .share {
    color: var(--muted);
    font-weight: 400;
  }
  .inline {
    display: grid;
    gap: 2px;
    padding-block-start: 12px;
    border-block-start: 1px solid var(--border);
    font-size: 13px;
  }
  .lbl {
    color: var(--muted);
    font-weight: 600;
  }
  p {
    margin: 0;
  }
</style>
