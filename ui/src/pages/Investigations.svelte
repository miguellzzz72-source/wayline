<script lang="ts">
  // REQ: NDI-007 (ADR-270) — the investigation report as a first-class page.
  import { api, type S } from '../lib/api';
  import { route, navigate } from '../lib/router.svelte';
  import ErrorNote from '../lib/components/ErrorNote.svelte';
  import { tr } from '../lib/i18n';
  import { dateTime } from '../lib/format';
  const { t } = tr('investigations');

  type Investigation = S['InvestigationView'];
  type Evidence = Investigation['report']['evidence'][number];

  let subject = $state(route.params.get('subject') ?? '');
  let from = $state(route.params.get('from') ?? '-6h');
  let result = $state<Investigation | null>(null);
  let error = $state<unknown>(null);
  let busy = $state(false);
  let selected = $state<Evidence | null>(null);

  $effect(() => {
    const asked = route.params.get('subject')?.trim();
    if (!asked) {
      result = null;
      return;
    }
    busy = true;
    api
      .investigate({
        subject: asked,
        from: route.params.get('from') || '-6h',
        limit: 1000,
      })
      .then((answer) => {
        result = answer;
        error = null;
        selected = answer.report.evidence[0] ?? null;
      })
      .catch((reason) => {
        result = null;
        selected = null;
        error = reason;
      })
      .finally(() => (busy = false));
  });

  function submit(event: SubmitEvent) {
    event.preventDefault();
    const asked = subject.trim();
    if (!asked) return;
    navigate('/investigations', { subject: asked, from: from.trim() || undefined });
  }

  function when(ms: number): string {
    return dateTime(ms / 1_000);
  }
</script>

<div class="page">
  <h1>{t('Investigations')}</h1>

  <form class="card row" onsubmit={submit}>
    <label class="field grow">{t('Subject')}
      <input
        name="subject"
        required
        placeholder={t('service:api or 192.168.1.20')}
        bind:value={subject}
      />
    </label>
    <label class="field narrow">{t('Window')}
      <input name="from" placeholder={t('-6h')} bind:value={from} />
    </label>
    <button class="primary" type="submit" disabled={busy}>{t('Investigate')}</button>
  </form>

  <ErrorNote {error} />
  {#if busy}<p class="muted" role="status" aria-busy="true">{t('Reading the query log and change markers…')}</p>{/if}

  {#if result}
    {#if result.truncated}
      <p class="small muted">{t('The answer is partial: some rows or nodes were left out.')}</p>
    {/if}

    <section class="card">
      <h2>{t('Diagnosis')}</h2>
      {#if result.report.note}
        <p class="muted">{result.report.note}</p>
      {/if}
      <ol class="hypotheses">
        {#each result.hypotheses as hypothesis (hypothesis.changeId)}
          <li>
            <div class="row">
              <span class="score" aria-label={`${hypothesis.score} / 100`}>{hypothesis.score}</span>
              <strong>{hypothesis.statement}</strong>
            </div>
            <p class="small muted">{hypothesis.changeId} · {when(hypothesis.changeAtMs)}</p>
          </li>
        {/each}
      </ol>
    </section>

    <section class="grid-2">
      <div class="card">
        <h2>{t('What changed')}</h2>
        {#if result.report.whatChanged.length === 0}
          <p class="muted">{t('No change marker in this window.')}</p>
        {:else}
          <ul>
            {#each result.report.whatChanged as change (change.id)}
              <li>
                <strong>{change.summary}</strong>
                <span class="small muted">{when(change.atMs)} · {change.source ?? ''} · {change.actor ?? ''}</span>
              </li>
            {/each}
          </ul>
        {/if}
      </div>

      <div class="card">
        <h2>{t('Affected')}</h2>
        {#if result.report.affected.length === 0}
          <p class="muted">{t('No dependent was reached.')}</p>
        {:else}
          <ul>
            {#each result.report.affected as hit (hit.node)}
              <li>
                <strong>{hit.node}</strong>
                <span class="small muted">{t('distance')} {hit.distance} · {hit.path.join(' → ')}</span>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    </section>

    <section class="grid-2">
      <div class="card">
        <h2>{t('Devices with failures')}</h2>
        {#if result.report.failing.length === 0}
          <p class="muted">{t('No failure signal in this window.')}</p>
        {:else}
          <ul>
            {#each result.report.failing as failing (failing.node)}
              <li>
                <strong>{failing.node}</strong>
                <span class="small muted">{failing.worst} · {failing.count} · {failing.summary}</span>
              </li>
            {/each}
          </ul>
        {/if}
      </div>

      <div class="card">
        <h2>{t('Evidence')}</h2>
        {#if result.report.evidence.length === 0}
          <p class="muted">{t('No evidence to show.')}</p>
        {:else}
          <div class="row">
            {#each result.report.evidence as evidence (evidence.id)}
              <button
                type="button"
                class="evidence"
                class:active={selected?.id === evidence.id}
                onclick={() => (selected = evidence)}
                aria-pressed={selected?.id === evidence.id}
              >
                {evidence.kind}: {evidence.reference}
              </button>
            {/each}
          </div>
          {#if selected}
            <div class="detail" aria-live="polite">
              <strong>{selected.summary}</strong>
              <p class="small muted">{when(selected.atMs)} · {selected.reference}</p>
            </div>
          {/if}
        {/if}
      </div>
    </section>

    <section class="card">
      <h2>{t('Next steps')}</h2>
      <ol>
        {#each result.report.actions as action}
          <li>{action}</li>
        {/each}
      </ol>
    </section>
  {/if}
</div>

<style>
  .grow { flex: 2 1 260px; }
  .field { flex: 1 1 160px; }
  .narrow { flex: 0 1 120px; }
  .hypotheses, ul, ol { margin: 0; padding-inline-start: 1.25rem; }
  li { margin-bottom: 0.75rem; }
  li span { display: block; }
  .score {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 2.5rem;
    padding: 0.15rem 0.4rem;
    border-radius: 999px;
    background: color-mix(in srgb, var(--accent) 14%, transparent);
    color: var(--accent-strong);
    font-weight: 700;
  }
  .evidence {
    border: 1px solid var(--card-border);
    border-radius: 999px;
    background: var(--surface-2);
    color: var(--text);
    padding: 0.25rem 0.7rem;
    font-size: 12px;
    cursor: pointer;
  }
  .evidence.active {
    border-color: var(--accent);
    color: var(--accent-strong);
  }
  .detail {
    margin-top: 0.75rem;
    padding: 0.75rem;
    border-inline-start: 3px solid var(--accent);
    background: var(--surface-2);
  }
</style>
