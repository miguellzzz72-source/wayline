<!-- REQ: API-001, API-005, AGT-001 — built-in interactive API explorer loaded on demand from
  Settings -> API tokens. Reads `/api/v1/openapi.json` directly with zero third-party viewer
  dependencies, supports both current session and Bearer token testing (`credentials: 'omit'` so
  the session cookie never masks a token's scope, and 401 never logs the user out), defaults
  `dryRun=true` where supported, and handles JSON, problem+json, SSE, and binary responses. -->
<script lang="ts">
  import { onDestroy } from 'svelte';
  import { getCsrf } from '../api';
  import { markHeld } from '../autostart';
  import { num } from '../format';
  import { session } from '../session.svelte';
  import { tr } from '../i18n';
  import {
    buildCurl,
    buildRequestUrl,
    exampleFromSchema,
    fetchOpenApiSpec,
    generateIdempotencyKey,
    type HttpMethod,
    type ParsedOp,
    type ParsedSpec,
  } from '../openapi';

  const { t } = tr('apiExplorer');

  interface Props {
    initialToken?: string;
    tokenNonce?: number;
    onTokenConsumed?: () => void;
  }
  let { initialToken = '', tokenNonce = 0, onTokenConsumed }: Props = $props();

  type AuthMode = 'session' | 'bearer';
  type RespKind = 'json' | 'problem' | 'text' | 'sse' | 'binary';

  interface ProblemBody {
    title?: string;
    detail?: string;
    code?: string;
    hint?: string;
  }

  interface ExplorerResponse {
    status: number;
    statusText: string;
    ms: number;
    contentType: string;
    sizeBytes: number;
    headers: [string, string][];
    kind: RespKind;
    text: string;
    problem?: ProblemBody;
    events?: { id: number; event: string; data: string }[];
    downloadUrl?: string;
    downloadName?: string;
    truncated?: boolean;
  }

  const MAX_RENDER_CHARS = 150_000;
  const MAX_SSE_EVENTS = 25;
  const HEADER_ALLOW = new Set([
    'content-type',
    'content-length',
    'content-disposition',
    'etag',
    'retry-after',
    'x-request-id',
    'x-ratelimit-limit',
    'x-ratelimit-remaining',
    'x-ratelimit-reset',
    'www-authenticate',
  ]);

  let spec = $state<ParsedSpec | null>(null);
  let loadError = $state<string | null>(null);
  let loadingSpec = $state(true);

  let authMode = $state<AuthMode>('session');
  let bearerToken = $state('');
  let showToken = $state(false);

  let search = $state('');
  let selectedTag = $state('all');
  let selectedMethod = $state<'ALL' | HttpMethod>('ALL');
  let selectedId = $state<string | null>(null);

  let pathValues = $state<Record<string, string>>({});
  let queryValues = $state<Record<string, string | boolean>>({});
  let bodyText = $state('');
  let bodyError = $state<string | null>(null);
  let reasonHeader = $state('');
  let ifMatchHeader = $state('');
  let idempotencyKey = $state('');

  let confirmLive = $state(false);
  let running = $state(false);
  let streaming = $state(false);
  let requestError = $state<string | null>(null);
  let resp = $state<ExplorerResponse | null>(null);
  let showFullBody = $state(false);
  let copiedCurl = $state(false);
  let copiedBody = $state(false);

  let activeAbort: AbortController | null = null;
  let lastNonce = -1;
  let nextEventId = 0;

  // Apply a newly created token passed from the API tokens banner (in memory only).
  $effect(() => {
    if (tokenNonce > 0 && tokenNonce !== lastNonce && initialToken) {
      lastNonce = tokenNonce;
      authMode = 'bearer';
      bearerToken = initialToken;
      showToken = false;
      onTokenConsumed?.();
    }
  });

  function revokeDownload(r: ExplorerResponse | null) {
    if (r?.downloadUrl) URL.revokeObjectURL(r.downloadUrl);
  }

  function stopStream() {
    if (activeAbort) {
      activeAbort.abort();
      activeAbort = null;
    }
    streaming = false;
    running = false;
  }

  onDestroy(() => {
    stopStream();
    revokeDownload(resp);
  });

  async function loadSpec() {
    loadingSpec = true;
    loadError = null;
    try {
      const parsed = await fetchOpenApiSpec();
      spec = parsed;
      if (parsed.ops.length > 0 && !selectedId) {
        const first = parsed.ops.find((o) => o.path === '/api/v1/system/info') ?? parsed.ops[0];
        selectOp(first, parsed);
      }
    } catch (err) {
      const msg = err instanceof Error && err.message.startsWith('HTTP ') ? err.message : '';
      loadError = msg
        ? t('Could not load OpenAPI specification ({status}).', { status: msg })
        : t('Could not reach the server to load the OpenAPI specification.');
    } finally {
      loadingSpec = false;
    }
  }

  void loadSpec();

  const filteredOps = $derived.by(() => {
    if (!spec) return [];
    const q = search.trim().toLowerCase();
    return spec.ops.filter((op) => {
      if (selectedTag !== 'all' && op.tag !== selectedTag) return false;
      if (selectedMethod !== 'ALL' && op.method !== selectedMethod) return false;
      if (q && !op.searchHaystack.includes(q)) return false;
      return true;
    });
  });

  const selectedOp = $derived<ParsedOp | null>(
    spec?.ops.find((o) => o.id === selectedId) ?? null,
  );

  function selectOp(op: ParsedOp, source: ParsedSpec | null = spec) {
    stopStream();
    revokeDownload(resp);
    selectedId = op.id;
    confirmLive = false;
    requestError = null;
    resp = null;
    showFullBody = false;
    bodyError = null;

    const nextPath: Record<string, string> = {};
    for (const p of op.pathParams) nextPath[p.name] = '';
    pathValues = nextPath;

    const nextQuery: Record<string, string | boolean> = {};
    for (const q of op.queryParams) {
      if (q.name === 'dryRun') {
        // REQ: AGT-002 — default dryRun on so exploring never changes live settings by accident.
        nextQuery[q.name] = true;
      } else if (q.type === 'boolean') {
        nextQuery[q.name] = q.defaultValue === true;
      } else {
        nextQuery[q.name] = '';
      }
    }
    queryValues = nextQuery;

    if (op.hasBody && op.bodySchema && source) {
      const sample = exampleFromSchema(op.bodySchema, source.schemas);
      bodyText = JSON.stringify(sample, null, 2);
    } else {
      bodyText = '';
    }
  }

  function resetExample() {
    if (!selectedOp || !spec) return;
    bodyError = null;
    bodyText = selectedOp.bodySchema
      ? JSON.stringify(exampleFromSchema(selectedOp.bodySchema, spec.schemas), null, 2)
      : '';
  }

  function formatBody() {
    bodyError = null;
    if (!bodyText.trim()) return;
    try {
      bodyText = JSON.stringify(JSON.parse(bodyText), null, 2);
    } catch {
      bodyError = t('Request body is not valid JSON.');
    }
  }

  const isDryRun = $derived(Boolean(selectedOp?.hasDryRun && queryValues.dryRun === true));

  const requestUrl = $derived(
    selectedOp ? buildRequestUrl(selectedOp.path, pathValues, queryValues) : '',
  );

  const missingPathParams = $derived(
    selectedOp ? selectedOp.pathParams.filter((p) => !(pathValues[p.name] ?? '').trim()).map((p) => p.name) : [],
  );

  const extraHeaders = $derived.by(() => {
    const h: Record<string, string> = {};
    if (reasonHeader.trim()) h['X-Wayline-Reason'] = reasonHeader.trim();
    if (ifMatchHeader.trim()) h['If-Match'] = ifMatchHeader.trim();
    if (idempotencyKey.trim()) h['Idempotency-Key'] = idempotencyKey.trim();
    return h;
  });

  const curlSnippet = $derived(
    selectedOp
      ? buildCurl({
          origin: typeof window !== 'undefined' ? window.location.origin : '',
          method: selectedOp.method,
          url: requestUrl,
          isSse: selectedOp.isSse,
          headers: extraHeaders,
          body: selectedOp.hasBody ? bodyText : undefined,
        })
      : '',
  );

  async function copyText(text: string, which: 'curl' | 'body') {
    try {
      await navigator.clipboard.writeText(text);
      if (which === 'curl') {
        copiedCurl = true;
        setTimeout(() => (copiedCurl = false), 1800);
      } else {
        copiedBody = true;
        setTimeout(() => (copiedBody = false), 1800);
      }
    } catch {
      // Clipboard may be unavailable on non-HTTPS origins; ignore cleanly.
    }
  }

  function onSendClick() {
    if (!selectedOp) return;
    requestError = null;
    bodyError = null;
    if (missingPathParams.length > 0) {
      requestError = t('Fill in required path parameter(s): {names}', {
        names: missingPathParams.join(', '),
      });
      return;
    }
    if (authMode === 'bearer' && !bearerToken.trim()) {
      requestError = t('Paste an API token or switch back to your current session.');
      return;
    }
    if (selectedOp.hasBody && bodyText.trim()) {
      try {
        JSON.parse(bodyText);
      } catch {
        bodyError = t('Request body is not valid JSON.');
        return;
      }
    }
    if (selectedOp.mutating && !isDryRun && !confirmLive) {
      confirmLive = true;
      return;
    }
    confirmLive = false;
    void executeRequest(selectedOp);
  }

  function extractFilename(disposition: string | null, fallbackPath: string): string {
    const m = disposition?.match(/filename="?([^";]+)"?/i);
    if (m?.[1]) return m[1];
    const leaf = fallbackPath.split('/').filter(Boolean).pop() ?? 'download';
    return `${leaf}.bin`;
  }

  async function executeRequest(op: ParsedOp) {
    stopStream();
    revokeDownload(resp);
    resp = null;
    showFullBody = false;
    requestError = null;
    running = true;

    const controller = new AbortController();
    activeAbort = controller;

    const headers: Record<string, string> = {
      accept: op.isSse ? 'text/event-stream' : 'application/json, */*',
      ...extraHeaders,
    };
    if (op.hasBody && bodyText.trim()) {
      headers['content-type'] = 'application/json';
    }
    if (authMode === 'bearer') {
      headers.authorization = `Bearer ${bearerToken.trim()}`;
    } else if (op.mutating) {
      const csrf = getCsrf();
      if (csrf) headers['x-csrf-token'] = csrf;
    }

    // REQ: API-004 (issue #193, ADR-263) — a live sign-out of this browser's session from here is a deliberate one too
    // (it does not go through `signOut()`): the sign-in page then waits for a click, as after the Sign out button.
    if (op.path === '/api/v1/auth/logout' && authMode === 'session') markHeld();

    const started = performance.now();
    try {
      // REQ: API-003, AGT-004 — `credentials: 'omit'` for Bearer tests ensures the browser's
      // HttpOnly session cookie is never sent alongside the token.
      const res = await fetch(requestUrl, {
        method: op.method,
        headers,
        credentials: authMode === 'bearer' ? 'omit' : 'same-origin',
        body: op.hasBody && bodyText.trim() ? bodyText : undefined,
        signal: controller.signal,
      });

      const ms = Math.max(0, Math.round(performance.now() - started));
      const contentType = res.headers.get('content-type') ?? '';
      const keptHeaders: [string, string][] = [];
      res.headers.forEach((v, k) => {
        if (HEADER_ALLOW.has(k.toLowerCase())) keptHeaders.push([k, v]);
      });

      if (contentType.includes('text/event-stream') && res.body) {
        streaming = true;
        const events: { id: number; event: string; data: string }[] = [];
        resp = {
          status: res.status,
          statusText: res.statusText,
          ms,
          contentType,
          sizeBytes: 0,
          headers: keptHeaders,
          kind: 'sse',
          text: '',
          events,
        };
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buf = '';
        let totalBytes = 0;
        let currentEvent = 'message';
        try {
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            totalBytes += value.byteLength;
            buf += decoder.decode(value, { stream: true });
            const chunks = buf.split('\n\n');
            buf = chunks.pop() ?? '';
            for (const block of chunks) {
              let evName = currentEvent;
              const dataLines: string[] = [];
              for (const line of block.split('\n')) {
                if (line.startsWith('event:')) evName = line.slice(6).trim();
                else if (line.startsWith('data:')) dataLines.push(line.slice(5).trim());
              }
              if (dataLines.length > 0) {
                nextEventId += 1;
                events.unshift({ id: nextEventId, event: evName, data: dataLines.join('\n') });
                if (events.length > MAX_SSE_EVENTS) events.pop();
              }
            }
            if (resp) {
              resp = { ...resp, sizeBytes: totalBytes, events: [...events] };
            }
            if (events.length >= MAX_SSE_EVENTS) {
              controller.abort();
              break;
            }
          }
        } catch (err) {
          if (!(err instanceof DOMException && err.name === 'AbortError')) {
            requestError = t('Stream ended with an error.');
          }
        } finally {
          streaming = false;
          running = false;
          activeAbort = null;
        }
        return;
      }

      if (
        contentType.includes('application/gzip') ||
        contentType.includes('application/octet-stream')
      ) {
        const blob = await res.blob();
        const downloadUrl = URL.createObjectURL(blob);
        resp = {
          status: res.status,
          statusText: res.statusText,
          ms,
          contentType,
          sizeBytes: blob.size,
          headers: keptHeaders,
          kind: 'binary',
          text: '',
          downloadUrl,
          downloadName: extractFilename(res.headers.get('content-disposition'), op.path),
        };
        return;
      }

      const rawText = await res.text();
      const sizeBytes = new TextEncoder().encode(rawText).byteLength;
      if (contentType.includes('problem+json')) {
        let pretty = rawText;
        let problem: ProblemBody | undefined;
        try {
          const parsed = JSON.parse(rawText) as ProblemBody;
          problem = parsed;
          pretty = JSON.stringify(parsed, null, 2);
        } catch {
          // Keep raw text.
        }
        resp = {
          status: res.status,
          statusText: res.statusText,
          ms,
          contentType,
          sizeBytes,
          headers: keptHeaders,
          kind: 'problem',
          text: pretty,
          problem,
        };
        return;
      }

      if (contentType.includes('json')) {
        let pretty = rawText;
        try {
          pretty = rawText ? JSON.stringify(JSON.parse(rawText), null, 2) : '';
        } catch {
          // Keep raw text.
        }
        resp = {
          status: res.status,
          statusText: res.statusText,
          ms,
          contentType,
          sizeBytes,
          headers: keptHeaders,
          kind: 'json',
          text: pretty,
          truncated: pretty.length > MAX_RENDER_CHARS,
        };
        return;
      }

      resp = {
        status: res.status,
        statusText: res.statusText,
        ms,
        contentType,
        sizeBytes,
        headers: keptHeaders,
        kind: 'text',
        text: rawText,
        truncated: rawText.length > MAX_RENDER_CHARS,
      };
    } catch (err) {
      if (!(err instanceof DOMException && err.name === 'AbortError')) {
        requestError = t('Request failed: could not reach the server.');
      }
    } finally {
      if (!streaming) {
        running = false;
        activeAbort = null;
      }
    }
  }

  function statusTone(code: number): 'ok' | 'warn' | 'bad' {
    if (code >= 200 && code < 300) return 'ok';
    if (code >= 400 && code < 500) return 'warn';
    return 'bad';
  }
</script>

<div class="explorer" data-testid="api-explorer">
  {#if loadingSpec}
    <p class="muted">{t('Loading OpenAPI specification…')}</p>
  {:else if loadError}
    <div class="notice bad">{loadError}</div>
    <div><button type="button" onclick={loadSpec}>{t('Retry')}</button></div>
  {:else if spec}
    <!-- Auth bar -->
    <div class="auth-bar">
      <div class="auth-switch">
        <span class="lbl" id="api-auth-lbl">{t('Authenticate as')}</span>
        <span class="seg small" role="group" aria-labelledby="api-auth-lbl">
          <button
            type="button"
            aria-pressed={authMode === 'session'}
            onclick={() => (authMode = 'session')}
            data-testid="explorer-auth-session"
          >
            {t('My session')}
            {#if session.user}
              <span class="muted" translate="no">({session.user.role})</span>
            {/if}
          </button>
          <button
            type="button"
            aria-pressed={authMode === 'bearer'}
            onclick={() => (authMode = 'bearer')}
            data-testid="explorer-auth-bearer"
          >
            {t('API token')}
          </button>
        </span>
      </div>

      {#if authMode === 'bearer'}
        <div class="token-row">
          <input
            class="mono token-input"
            type={showToken ? 'text' : 'password'}
            autocomplete="off"
            spellcheck="false"
            aria-label={t('API token')}
            placeholder={t('Paste token (tt_…)')}
            bind:value={bearerToken}
            data-testid="explorer-bearer-input"
          />
          <button type="button" onclick={() => (showToken = !showToken)}>
            {showToken ? t('Hide') : t('Show')}
          </button>
          {#if bearerToken}
            <button type="button" onclick={() => (bearerToken = '')}>{t('Clear')}</button>
          {/if}
        </div>
        <p class="muted small">
          {t('Kept in memory only. Browser cookies are omitted so requests test only this token\'s permissions; 401/403 will not sign you out.')}
        </p>
      {/if}
    </div>

    <!-- Search & filters -->
    <div class="filters">
      <input
        type="search"
        aria-label={t('Search endpoints')}
        placeholder={t('Search paths or descriptions…')}
        bind:value={search}
        data-testid="explorer-search"
      />
      <select
        aria-label={t('Filter by HTTP method')}
        bind:value={selectedMethod}
        data-testid="explorer-method-filter"
      >
        <option value="ALL">{t('All methods')}</option>
        <option value="GET" translate="no">GET</option>
        <option value="POST" translate="no">POST</option>
        <option value="PUT" translate="no">PUT</option>
        <option value="PATCH" translate="no">PATCH</option>
        <option value="DELETE" translate="no">DELETE</option>
      </select>
    </div>

    <div class="tag-pills" role="group" aria-label={t('Filter by area')}>
      <button
        type="button"
        class="pill"
        aria-pressed={selectedTag === 'all'}
        onclick={() => (selectedTag = 'all')}
      >
        {t('All')} <span class="count" translate="no">{num(spec.ops.length)}</span>
      </button>
      {#each spec.tags as tag (tag.name)}
        <button
          type="button"
          class="pill"
          aria-pressed={selectedTag === tag.name}
          onclick={() => (selectedTag = tag.name)}
          data-testid={`explorer-tag-${tag.name}`}
        >
          <span translate="no">{tag.name}</span>
          <span class="count" translate="no">{num(tag.count)}</span>
        </button>
      {/each}
    </div>

    <!-- Master-detail workbench -->
    <div class="workbench">
      <div class="op-list" role="region" aria-label={t('Endpoints')}>
        {#if filteredOps.length === 0}
          <p class="muted small empty-msg">{t('No endpoints match this filter.')}</p>
        {:else}
          <ul class="ops">
            {#each filteredOps as op (op.id)}
              <li>
                <button
                  type="button"
                  class="op-item"
                  class:active={selectedId === op.id}
                  aria-current={selectedId === op.id ? 'true' : undefined}
                  onclick={() => selectOp(op)}
                  data-testid={`explorer-op-${op.method}-${op.path}`}
                >
                  <span class="method m-{op.method.toLowerCase()}" translate="no">{op.method}</span>
                  <span class="op-meta">
                    <span class="mono op-path" translate="no">{op.path}</span>
                    {#if op.summary}
                      <span class="op-sum muted small" translate="no">{op.summary}</span>
                    {/if}
                  </span>
                </button>
              </li>
            {/each}
          </ul>
        {/if}
      </div>

      <div class="detail" role="region" aria-label={t('Request and response')}>
        {#if !selectedOp}
          <p class="muted">{t('Select an endpoint from the list to inspect and test it.')}</p>
        {:else}
          <div class="detail-head">
            <span class="method m-{selectedOp.method.toLowerCase()}" translate="no">{selectedOp.method}</span>
            <code class="mono detail-path" translate="no">{selectedOp.path}</code>
          </div>
          {#if selectedOp.summary}
            <p class="detail-summary" translate="no">{selectedOp.summary}</p>
          {/if}
          {#if selectedOp.description}
            <p class="muted small detail-desc" translate="no">{selectedOp.description}</p>
          {/if}

          <!-- Path parameters -->
          {#if selectedOp.pathParams.length > 0}
            <div class="section">
              <h3>{t('Path parameters')}</h3>
              <div class="param-grid">
                {#each selectedOp.pathParams as p (p.name)}
                  <label class="field">
                    <span>
                      <code class="mono" translate="no">{p.name}</code>
                      <span class="req">{t('required')}</span>
                    </span>
                    <input
                      type="text"
                      class="mono"
                      required
                      value={pathValues[p.name] ?? ''}
                      oninput={(e) => (pathValues = { ...pathValues, [p.name]: e.currentTarget.value })}
                      data-testid={`explorer-path-${p.name}`}
                    />
                    {#if p.description}
                      <span class="muted small" translate="no">{p.description}</span>
                    {/if}
                  </label>
                {/each}
              </div>
            </div>
          {/if}

          <!-- Query parameters -->
          {#if selectedOp.queryParams.length > 0}
            <div class="section">
              <h3>{t('Query parameters')}</h3>
              <div class="param-grid">
                {#each selectedOp.queryParams as q (q.name)}
                  {#if q.type === 'boolean'}
                    <label class="check-field">
                      <input
                        type="checkbox"
                        checked={queryValues[q.name] === true}
                        onchange={(e) => {
                          queryValues = { ...queryValues, [q.name]: e.currentTarget.checked };
                          confirmLive = false;
                        }}
                        data-testid={`explorer-query-${q.name}`}
                      />
                      <span>
                        <code class="mono" translate="no">{q.name}</code>
                        {#if q.name === 'dryRun'}
                          <span class="badge ok">{t('safe preview')}</span>
                        {/if}
                        {#if q.description}
                          <span class="muted small block" translate="no">{q.description}</span>
                        {/if}
                      </span>
                    </label>
                  {:else if q.enumValues.length > 0}
                    <label class="field">
                      <span>
                        <code class="mono" translate="no">{q.name}</code>
                        {#if q.required}<span class="req">{t('required')}</span>{/if}
                      </span>
                      <select
                        value={String(queryValues[q.name] ?? '')}
                        onchange={(e) => (queryValues = { ...queryValues, [q.name]: e.currentTarget.value })}
                        data-testid={`explorer-query-${q.name}`}
                      >
                        <option value="">{t('(unset)')}</option>
                        {#each q.enumValues as ev (ev)}
                          <option value={ev} translate="no">{ev}</option>
                        {/each}
                      </select>
                      {#if q.description}
                        <span class="muted small" translate="no">{q.description}</span>
                      {/if}
                    </label>
                  {:else}
                    <label class="field">
                      <span>
                        <code class="mono" translate="no">{q.name}</code>
                        {#if q.required}<span class="req">{t('required')}</span>{/if}
                      </span>
                      <input
                        type={q.type === 'number' ? 'number' : 'text'}
                        class="mono"
                        value={String(queryValues[q.name] ?? '')}
                        placeholder={q.defaultValue !== undefined ? String(q.defaultValue) : ''}
                        oninput={(e) => (queryValues = { ...queryValues, [q.name]: e.currentTarget.value })}
                        data-testid={`explorer-query-${q.name}`}
                      />
                      {#if q.description}
                        <span class="muted small" translate="no">{q.description}</span>
                      {/if}
                    </label>
                  {/if}
                {/each}
              </div>
            </div>
          {/if}

          <!-- Optional headers (reason, If-Match, Idempotency-Key) -->
          {#if selectedOp.mutating}
            <details class="section headers-box" open={authMode === 'bearer'}>
              <summary>{t('Optional headers')}</summary>
              <div class="param-grid">
                <label class="field">
                  <span>
                    <code class="mono" translate="no">X-Wayline-Reason</code>
                    <span class="muted small">{t('(required for agent writes)')}</span>
                  </span>
                  <input
                    type="text"
                    placeholder={t('Why this change is being made')}
                    bind:value={reasonHeader}
                    data-testid="explorer-header-reason"
                  />
                </label>
                <label class="field">
                  <code class="mono" translate="no">If-Match</code>
                  <input
                    type="text"
                    class="mono"
                    placeholder={t('Config version, e.g. "7"')}
                    bind:value={ifMatchHeader}
                  />
                </label>
                <div class="field">
                  <label for="explorer-idem"><code class="mono" translate="no">Idempotency-Key</code></label>
                  <div class="row">
                    <input
                      id="explorer-idem"
                      type="text"
                      class="mono"
                      bind:value={idempotencyKey}
                    />
                    <button type="button" onclick={() => (idempotencyKey = generateIdempotencyKey())}>
                      {t('Generate')}
                    </button>
                  </div>
                </div>
              </div>
            </details>
          {/if}

          <!-- Request body -->
          {#if selectedOp.hasBody}
            <div class="section">
              <div class="section-head">
                <h3>{t('Request body (JSON)')}</h3>
                <div class="row">
                  <button type="button" class="link" onclick={formatBody}>{t('Format')}</button>
                  <button type="button" class="link" onclick={resetExample}>{t('Reset example')}</button>
                </div>
              </div>
              <textarea
                class="mono body-input"
                rows="8"
                spellcheck="false"
                aria-label={t('Request body JSON')}
                bind:value={bodyText}
                oninput={() => (bodyError = null)}
                data-testid="explorer-body"
              ></textarea>
              {#if bodyError}
                <div class="notice bad small">{bodyError}</div>
              {/if}
            </div>
          {/if}

          <!-- Resolved request URL + actions -->
          <div class="url-preview mono small" translate="no">{selectedOp.method} {requestUrl}</div>

          {#if confirmLive}
            <div class="notice warn confirm-box" data-testid="explorer-confirm-live">
              <p>
                {#if selectedOp.path === '/api/v1/auth/logout' && authMode === 'session'}
                  {t('This sends a live request using your current session and will sign you out of the web UI.')}
                {:else}
                  {t('This sends a live {method} request without dryRun and may change running state.', { method: selectedOp.method })}
                {/if}
              </p>
              <div class="row">
                <button
                  type="button"
                  class="danger"
                  onclick={onSendClick}
                  data-testid="explorer-confirm-send"
                >
                  {t('Confirm live {method}', { method: selectedOp.method })}
                </button>
                <button type="button" onclick={() => (confirmLive = false)}>{t('Cancel')}</button>
              </div>
            </div>
          {/if}

          <div class="actions">
            {#if streaming}
              <button type="button" class="danger" onclick={stopStream} data-testid="explorer-stop">
                {t('Stop stream')}
              </button>
            {:else}
              <button
                type="button"
                class="primary"
                disabled={running}
                aria-busy={running}
                onclick={onSendClick}
                data-testid="explorer-send"
              >
                {#if running}
                  {t('Sending…')}
                {:else if isDryRun}
                  {t('Run dry run')}
                {:else}
                  {t('Send request')}
                {/if}
              </button>
            {/if}
            <button
              type="button"
              onclick={() => copyText(curlSnippet, 'curl')}
              data-testid="explorer-copy-curl"
            >
              {copiedCurl ? t('Copied curl') : t('Copy curl')}
            </button>
          </div>

          <details class="curl-box">
            <summary>{t('curl command')}</summary>
            <pre class="mono code-block" translate="no" data-testid="explorer-curl-preview">{curlSnippet}</pre>
          </details>

          {#if requestError}
            <div class="notice bad" data-testid="explorer-error">{requestError}</div>
          {/if}

          <!-- Response -->
          {#if resp}
            <div class="response" data-testid="explorer-response">
              <div class="resp-head">
                <span class="badge {statusTone(resp.status)}" translate="no" data-testid="explorer-status">
                  {resp.status} {resp.statusText}
                </span>
                <span class="muted small" translate="no">{num(resp.ms)} ms</span>
                <span class="muted small" translate="no">{num(resp.sizeBytes)} B</span>
                {#if resp.text}
                  <button
                    type="button"
                    class="link copy-resp"
                    onclick={() => copyText(resp?.text ?? '', 'body')}
                  >
                    {copiedBody ? t('Copied') : t('Copy body')}
                  </button>
                {/if}
              </div>

              {#if resp.headers.length > 0}
                <details class="resp-headers">
                  <summary>{t('Response headers')} ({num(resp.headers.length)})</summary>
                  <dl class="hdr-list mono small" translate="no">
                    {#each resp.headers as [k, v] (k)}
                      <dt>{k}</dt>
                      <dd>{v}</dd>
                    {/each}
                  </dl>
                </details>
              {/if}

              {#if resp.kind === 'problem' && resp.problem}
                <div class="notice warn problem-box">
                  {#if resp.problem.code}
                    <div class="mono small" translate="no"><strong>{resp.problem.code}</strong></div>
                  {/if}
                  {#if resp.problem.detail}
                    <div translate="no">{resp.problem.detail}</div>
                  {/if}
                  {#if resp.problem.hint}
                    <div class="muted small" translate="no">{resp.problem.hint}</div>
                  {/if}
                </div>
                <pre class="mono code-block" translate="no" data-testid="explorer-response-body">{resp.text}</pre>
              {:else if resp.kind === 'sse'}
                <p class="muted small">
                  {streaming
                    ? t('Listening for live events (up to {n})…', { n: MAX_SSE_EVENTS })
                    : t('Stream stopped ({n} events captured).', { n: resp.events?.length ?? 0 })}
                </p>
                <div class="sse-list">
                  {#each resp.events ?? [] as ev (ev.id)}
                    <div class="sse-item">
                      <span class="badge" translate="no">{ev.event}</span>
                      <pre class="mono small" translate="no">{ev.data}</pre>
                    </div>
                  {/each}
                </div>
              {:else if resp.kind === 'binary'}
                <div class="notice ok">
                  <p>
                    {t('Binary response ready to download ({bytes} bytes).', { bytes: num(resp.sizeBytes) })}
                  </p>
                  {#if resp.downloadUrl}
                    <a class="button" href={resp.downloadUrl} download={resp.downloadName}>
                      {t('Download {name}', { name: resp.downloadName ?? 'file' })}
                    </a>
                  {/if}
                </div>
              {:else}
                {@const shown =
                  resp.truncated && !showFullBody
                    ? resp.text.slice(0, MAX_RENDER_CHARS)
                    : resp.text}
                <pre class="mono code-block" translate="no" data-testid="explorer-response-body">{shown || t('(empty response)')}</pre>
                {#if resp.truncated && !showFullBody}
                  <button type="button" class="link" onclick={() => (showFullBody = true)}>
                    {t('Show full response')}
                  </button>
                {/if}
              {/if}
            </div>
          {/if}
        {/if}
      </div>
    </div>
  {/if}
</div>

<style>
  .explorer {
    display: flex;
    flex-direction: column;
    gap: 12px;
    margin-block-start: 12px;
  }

  .auth-bar {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 12px;
    background: var(--surface-2);
    border-radius: 8px;
    border: 1px solid var(--border);
  }

  .auth-switch {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }

  .lbl {
    font-size: 0.85rem;
    font-weight: 600;
  }

  .token-row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }

  .token-input {
    flex: 1 1 220px;
    min-inline-size: 0;
  }

  .filters {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }

  .filters input[type='search'] {
    flex: 1 1 220px;
    min-inline-size: 0;
  }

  .tag-pills {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }

  .pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 4px 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--surface);
    font-size: 0.82rem;
    cursor: pointer;
  }

  .pill[aria-pressed='true'] {
    background: var(--accent);
    color: var(--accent-text);
    border-color: var(--accent);
  }

  .pill .count {
    opacity: 0.75;
    font-size: 0.75rem;
  }

  .workbench {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 14px;
    align-items: start;
  }

  @media (min-width: 920px) {
    .workbench {
      grid-template-columns: minmax(260px, 340px) minmax(0, 1fr);
    }
  }

  .op-list {
    border: 1px solid var(--border);
    border-radius: 8px;
    max-block-size: 560px;
    overflow-y: auto;
    background: var(--surface);
  }

  .ops {
    list-style: none;
    margin: 0;
    padding: 0;
  }

  .ops li + li {
    border-block-start: 1px solid var(--border);
  }

  .op-item {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    inline-size: 100%;
    text-align: start;
    padding: 8px 10px;
    border: 0;
    border-radius: 0;
    background: transparent;
    cursor: pointer;
  }

  .op-item:hover {
    background: var(--surface-2);
  }

  .op-item.active {
    background: var(--surface-2);
    box-shadow: inset 3px 0 0 var(--accent);
  }

  .op-meta {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-inline-size: 0;
    flex: 1;
  }

  .op-path {
    font-size: 0.82rem;
    overflow-wrap: anywhere;
  }

  .op-sum {
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }

  .empty-msg {
    padding: 14px;
    margin: 0;
  }

  .method {
    display: inline-block;
    font-family: var(--mono);
    font-size: 0.7rem;
    font-weight: 700;
    padding: 2px 6px;
    border-radius: 4px;
    flex-shrink: 0;
    letter-spacing: 0.02em;
  }

  .m-get {
    background: color-mix(in srgb, var(--ok) 18%, transparent);
    color: var(--ok-strong);
  }

  .m-post {
    background: color-mix(in srgb, var(--info) 18%, transparent);
    color: var(--info);
  }

  .m-put,
  .m-patch {
    background: color-mix(in srgb, var(--warn) 18%, transparent);
    color: var(--warn-strong);
  }

  .m-delete {
    background: color-mix(in srgb, var(--bad) 18%, transparent);
    color: var(--bad-strong);
  }

  .detail {
    display: flex;
    flex-direction: column;
    gap: 12px;
    min-inline-size: 0;
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 14px;
    background: var(--surface);
  }

  .detail-head {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .detail-path {
    font-size: 0.95rem;
    font-weight: 600;
    overflow-wrap: anywhere;
  }

  .detail-summary {
    margin: 0;
    font-weight: 500;
  }

  .detail-desc {
    margin: 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .section {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .section h3 {
    margin: 0;
    font-size: 0.85rem;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
  }

  .section-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .param-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
    gap: 10px;
  }

  .check-field {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    font-size: 0.88rem;
  }

  .block {
    display: block;
    margin-block-start: 2px;
  }

  .req {
    font-size: 0.72rem;
    color: var(--bad-strong);
    margin-inline-start: 4px;
  }

  .headers-box summary,
  .curl-box summary,
  .resp-headers summary {
    cursor: pointer;
    font-size: 0.85rem;
    color: var(--muted);
  }

  .headers-box[open] .param-grid {
    margin-block-start: 8px;
  }

  .body-input {
    inline-size: 100%;
    box-sizing: border-box;
    font-size: 0.82rem;
    resize: vertical;
  }

  .url-preview {
    padding: 6px 10px;
    border-radius: 6px;
    background: var(--surface-2);
    overflow-wrap: anywhere;
  }

  .confirm-box {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .confirm-box p {
    margin: 0;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    align-items: center;
  }

  .response {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-block-start: 10px;
    border-block-start: 1px solid var(--border);
  }

  .resp-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }

  .copy-resp {
    margin-inline-start: auto;
  }

  .hdr-list {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 4px 12px;
    margin: 6px 0 0;
  }

  .hdr-list dt {
    color: var(--muted);
  }

  .hdr-list dd {
    margin: 0;
    overflow-wrap: anywhere;
  }

  .problem-box {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .code-block {
    margin: 0;
    padding: 10px 12px;
    background: var(--surface-2);
    border-radius: 6px;
    border: 1px solid var(--border);
    max-block-size: 420px;
    overflow: auto;
    font-size: 0.8rem;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .sse-list {
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-block-size: 360px;
    overflow-y: auto;
  }

  .sse-item {
    padding: 6px 8px;
    background: var(--surface-2);
    border-radius: 6px;
    border: 1px solid var(--border);
  }

  .sse-item pre {
    margin: 4px 0 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
</style>
