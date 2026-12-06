<script lang="ts">
  import type { Snippet } from 'svelte';
  import Logo from '../lib/components/Logo.svelte';
  import LanguageSetting from '../lib/components/LanguageSetting.svelte';

  let { title, children }: { title: string; children: Snippet } = $props();
</script>

<main class="shell">
  <div class="card box">
    <div class="brand"><Logo /> <span translate="no">Wayline</span></div>
    <h1>{title}</h1>
    {@render children()}
    <!-- REQ: API-012 (ADR-189) — a reader who cannot read the page, or does not know which language it is in,
      changes it here: the sign-in and first-run pages are where nobody can reach Settings yet. -->
    <LanguageSetting variant="inline" />
  </div>
</main>

<style>
  .shell {
    min-height: 100vh;
    display: grid;
    place-items: center;
    padding: 16px;
  }
  .box {
    width: min(400px, 100%);
    display: grid;
    gap: 14px;
    padding: 24px;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 8px;
    font-weight: 700;
    color: var(--muted);
  }
</style>
