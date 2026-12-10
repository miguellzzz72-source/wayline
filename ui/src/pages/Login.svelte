<script lang="ts">
  // REQ: API-003 — password sign-in, then a TOTP or recovery code when the account needs one.
  import { onDestroy } from 'svelte';
  import { api, ApiError } from '../lib/api';
  import { markTried, readGate } from '../lib/autostart';
  import { devpack } from '../lib/i18n/devpack';
  import { session, signedIn } from '../lib/session.svelte';
  import { route } from '../lib/router.svelte';
  import ErrorNote from '../lib/components/ErrorNote.svelte';
  import AuthShell from './AuthShell.svelte';
  import { tr } from '../lib/i18n';
  const { t } = tr('login');

  let username = $state('');
  let password = $state('');
  let totp = $state('');
  let recovery = $state('');
  let needCode = $state(false);
  let useRecovery = $state(false);
  let busy = $state(false);
  let error = $state<unknown>(null);

  // REQ: API-004 — "Sign in with ..." returns here; failures come back as ?loginError=.
  const loginError = $derived(route.params.get('loginError'));
  // The page to come back to after signing in. `loginError` drops the route, as it always did. REQ: API-004 (issue #193,
  // ADR-263) — `autostart` (the switch that only shows the buttons) is taken out of the hash and the rest of the route is
  // kept: it is never carried through the provider.
  const back = $derived.by(() => {
    void route.path;
    void route.params;
    const h = location.hash;
    if (!h || h.includes('loginError')) return '/#/';
    const q = h.indexOf('?');
    if (q < 0) return `/${h}`;
    const keep = h
      .slice(q + 1)
      .split('&')
      .filter((kv) => kv.split('=')[0] !== 'autostart');
    return `/${h.slice(0, q)}${keep.length ? `?${keep.join('&')}` : ''}`;
  });
  const startUrl = (id: string) =>
    `/api/v1/auth/oidc/${encodeURIComponent(id)}/start?returnTo=${encodeURIComponent(back)}`;

  // REQ: API-004 (issue #193, ADR-263) — with `[auth.oidc] auto_start`, the page starts the one provider's sign-in itself,
  // once. The server says so for this client (`autoStart`, only with one provider and no password form offered), and the
  // page checks what that rests on: one provider, `autoStart`, no password form, no refusal in the address, no
  // `#/?autostart=off` (shows the buttons, never kept), and what this browser remembers (`lib/autostart.ts`): no
  // deliberate sign-out waiting, no automatic start of this tab in the last 10 minutes, storage that keeps its marks.
  const manual = $derived(route.params.get('autostart') === 'off');
  const only = $derived(session.oidc.length === 1 ? session.oidc[0] : null);
  const offered = $derived(only !== null && only.autoStart === true && !session.localLogin);
  // Read once, when this page is first shown: the marks do not change what this page does while it is open.
  const gate = $derived(offered ? readGate(Date.now()) : null);
  const armed = $derived(!!gate && gate.usable && !gate.held && !gate.tried && !manual && !loginError);
  // The browser was sent to the provider and this page is still, or again, here (Back, Stop, a slow provider).
  let returned = $state(false);
  // This page sent the browser to the provider (the mark was kept and the address was asked for).
  let sent = $state(false);
  let started = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const going = $derived(armed && !returned);
  // Said under the refusal, and where this tab started a sign-in itself in the last 10 minutes (from this page or an
  // earlier one of the tab); never after a deliberate sign-out, or with the switch. It says what happened, and not why
  // the person is back.
  const pausedAfterError = $derived(offered && !!gate?.usable && !manual && !!loginError);
  const pausedAfterTry = $derived(offered && !!gate?.usable && !manual && !loginError && !gate.held && (gate.tried || sent));

  function giveUp() {
    clearTimeout(timer);
    returned = true;
    devpack.leaving = false;
  }
  $effect(() => {
    if (!going || started || !only) return;
    started = true;
    // Written before the page leaves, and read back: a browser that cannot keep it starts nothing by itself.
    if (!markTried(Date.now())) {
      returned = true;
      return;
    }
    sent = true;
    // REQ: API-013 (ADR-190) — a page that leaves for the provider is never reloaded by a test language pack's code.
    devpack.leaving = true;
    // A page that is still here after 5 seconds (Stop was pressed, the provider is slow) shows the button.
    timer = setTimeout(giveUp, 5000);
    // `replace`: the sign-in page does not stay in the history, so Back from the provider never lands on a page that
    // would send the browser on again.
    location.replace(startUrl(only.id));
  });
  // Back from the provider may show this page again from the browser's back-forward cache, as it was: it waits for a click.
  function shownAgain(e: PageTransitionEvent) {
    if (e.persisted && started) giveUp();
  }
  onDestroy(() => clearTimeout(timer));

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    busy = true;
    error = null;
    try {
      const r = await api.login({
        username,
        password,
        totp: needCode && !useRecovery ? totp : undefined,
        recoveryCode: needCode && useRecovery ? recovery : undefined,
      });
      signedIn(r);
    } catch (err) {
      if (err instanceof ApiError && err.code === 'totp_required') {
        needCode = true;
      } else {
        error = err;
      }
    } finally {
      busy = false;
    }
  }
</script>

<svelte:window onpageshow={shownAgain} />

<AuthShell title={t('Sign in')}>
  {#if going}
    <!-- REQ: API-004 (issue #193, ADR-263) — no button and no form while the browser is on its way: nothing to click. -->
    <p class="muted" role="status" data-testid="autostart-going">{t('Taking you to {name} to sign in…', { name: only?.name ?? '' })}</p>
  {:else}
  {#if loginError}
    <div class="notice bad provider-error" role="alert">{loginError}</div>
  {/if}
  {#if pausedAfterError}
    <p class="muted small" data-testid="autostart-paused">{t('Automatic sign-in is paused because the last try did not work.')}</p>
  {:else if pausedAfterTry}
    <p class="muted small" role="status" data-testid="autostart-paused">{t('Automatic sign-in is paused because this tab started a sign-in by itself recently. Choose the button to sign in.')}</p>
  {/if}
  {#if session.oidc.length}
    <div class="providers">
      {#each session.oidc as p (p.id)}
        <a class="btn provider" href={startUrl(p.id)}>{t('Sign in with {name}', { name: p.name })}</a>
      {/each}
    </div>
    <!-- REQ: API-004 (ADR-175) — with password sign-in limited to admins on trusted networks, say what the form is. -->
    {#if session.localLogin}<div class="or muted small">{session.passwordLoginRestricted ? t('or, as an admin on a trusted network, with a password') : t('or with a password')}</div>{/if}
  {/if}
  {#if !session.localLogin}
    <p class="muted small">{t('Password sign-in is turned off on this server.')}</p>
  {:else}
  <form class="stack" onsubmit={submit}>
    {#if !needCode}
      <label class="field">{t('Username')}
        <input name="username" autocomplete="username" required bind:value={username} />
      </label>
      <label class="field">{t('Password')}
        <input name="password" type="password" autocomplete="current-password" required bind:value={password} />
      </label>
    {:else if !useRecovery}
      <p class="muted">{t('Enter the 6-digit code from your authenticator app.')}</p>
      <!-- REQ: API-003 (issue #64) — in a quoted attribute Svelte reads `{6}` as an expression, so the pattern is one. -->
      <label class="field">{t('Code')}
        <input name="totp" title={t('6 digits')} inputmode="numeric" autocomplete="one-time-code" pattern={'[0-9]{6}'} maxlength="6" required bind:value={totp} />
      </label>
      <button type="button" class="link" onclick={() => (useRecovery = true)}>{t('Use a recovery code instead')}</button>
    {:else}
      <label class="field">{t('Recovery code')}
        <input name="recovery" autocomplete="off" required bind:value={recovery} placeholder={t('xxxxx-xxxxx')} />
      </label>
      <button type="button" class="link" onclick={() => (useRecovery = false)}>{t('Use the app code instead')}</button>
    {/if}
    <ErrorNote {error} />
    <button class="primary" type="submit" disabled={busy}>{busy ? t('Signing in…') : t('Sign in')}</button>
  </form>
  {#if session.passwordLoginRestricted}
    <p class="muted small" data-testid="password-restricted">{t('Password sign-in is limited to admins on trusted networks. Use it when your sign-in provider is down.')}</p>
  {/if}
  {/if}
  {/if}
</AuthShell>

<style>
  .providers {
    display: grid;
    gap: 8px;
  }
  .provider {
    display: block;
    text-align: center;
    font-weight: 600;
    padding: 9px 12px;
  }
  .or {
    text-align: center;
  }
</style>
