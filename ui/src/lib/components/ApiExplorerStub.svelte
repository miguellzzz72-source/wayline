<!-- REQ: API-001, API-005 — Settings -> API tokens: "API explorer". Starts collapsed; its code
  is a lazy-loaded chunk fetched on Open or when clicking "Test in explorer" on a newly created
  token. A tab opened before an upgrade asks for a chunk the new server no longer has: it says
  to reload. -->
<script lang="ts">
  import type { Component } from 'svelte';
  import HelpButton from './HelpButton.svelte';
  import { tr } from '../i18n';
  import T from '../i18n/T.svelte';

  const { t } = tr('apiExplorerStub');

  interface Props {
    initialToken?: string;
    tokenNonce?: number;
    onTokenConsumed?: () => void;
  }
  let { initialToken = '', tokenNonce = 0, onTokenConsumed }: Props = $props();

  type ExplorerComp = Component<{ initialToken?: string; tokenNonce?: number; onTokenConsumed?: () => void }>;

  let open = $state(false);
  let Explorer = $state<ExplorerComp | null>(null);
  let stale = $state(false);
  let lastNonce = -1;

  function loadExplorer() {
    open = true;
    if (Explorer) return;
    stale = false;
    void import('./ApiExplorer.svelte').then(
      (m) => (Explorer = m.default),
      () => (stale = true),
    );
  }

  // Auto-expand when the user clicks "Test in explorer" on a freshly created token.
  $effect(() => {
    if (tokenNonce > 0 && tokenNonce !== lastNonce && initialToken) {
      lastNonce = tokenNonce;
      loadExplorer();
    }
  });
</script>

{#snippet openapi()}<a href="/api/v1/openapi.json" target="_blank" rel="noreferrer" translate="no">/api/v1/openapi.json</a>{/snippet}

<section class="card" data-testid="api-explorer-card" aria-labelledby="api-explorer-heading">
  <div class="explorer-head">
    <h2 id="api-explorer-heading">{t('API explorer')}<HelpButton id="api-explorer" /></h2>
    <div class="row">
      {#if open}
        <button type="button" onclick={() => (open = false)} data-testid="api-explorer-toggle">
          {t('Collapse')}
        </button>
      {:else}
        <button type="button" onclick={loadExplorer} data-testid="api-explorer-toggle">
          {t('Explore API')}
        </button>
      {/if}
    </div>
  </div>
  <p class="muted small">
    <T
      ctx="apiExplorerStub"
      msg={'Browse endpoints from <openapi/>, try calls with your session or an API token, and copy curl commands.'}
      {openapi}
    />
  </p>

  {#if open}
    {#if Explorer}
      <Explorer {initialToken} {tokenNonce} {onTokenConsumed} />
    {:else if stale}
      <p role="status" data-testid="api-explorer-stale">{t('Wayline was updated: reload this page.')}</p>
      <button type="button" onclick={() => location.reload()}>{t('Reload')}</button>
    {:else}
      <p class="muted small">{t('Loading API explorer…')}</p>
    {/if}
  {/if}
</section>

<style>
  .explorer-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .explorer-head h2 {
    margin: 0;
  }
</style>
