<script lang="ts">
  // REQ: API-010 — a device anywhere in the UI (top clients, query log, live tail): a menu with
  // "Name this device…", "Add to group…", and "Show queries". Naming stores a device through
  // the API; names are resolved when read, so the new name shows on past queries too.
  import { api, ApiError, type S } from '../api';
  import { href } from '../router.svelte';
  import { session } from '../session.svelte';
  import Drawer from './Drawer.svelte';
  import HelpButton from './HelpButton.svelte';
  import ChangePreview from './ChangePreview.svelte';
  import Icon from './Icon.svelte';
  import { groupFromText, loadWorkloads, podAt, workloadOf } from '../workloads.svelte';

  let {
    ip,
    name = null,
    onchanged,
    display,
  }: {
    ip: string;
    name?: string | null;
    onchanged?: (name: string) => void;
    /** What to show in place of the name (a pod's workload for its full pod name); the name is still the device's. */
    display?: string;
  } = $props();

  let open = $state(false);
  let editing = $state<'name' | 'groups' | 'workload' | null>(null);
  let root = $state<HTMLElement | undefined>();

  // REQ: FLT-017 — a Kubernetes workload (by its key, a pod address, or its name): its glyph,
  // its name, and the pod on hover; Kubernetes names it, and "Add to group…" writes a rule.
  $effect(() => {
    void loadWorkloads();
  });
  const workload = $derived(workloadOf(ip) ?? workloadOf(name));
  const pod = $derived(podAt(ip));
  const label = $derived(workload ? (name ?? workload.name) : (name ?? ip));
  const tip = $derived(
    workload
      ? `Kubernetes workload ${workload.name}${pod ? ` (pod ${pod}, ${ip})` : workload.pods.length ? ` (pods: ${workload.pods.map((p) => p.name).join(', ')})` : ''}`
      : name
        ? `${name} (${ip})`
        : ip,
  );
  let wGroup = $state('');
  let preview = $state<S['ConfigChange'] | null>(null);

  // Form state, loaded when the drawer opens.
  let existing = $state<S['ClientInfo'] | null>(null);
  let groups = $state<S['GroupInfo'][]>([]);
  let newName = $state('');
  let chosen = $state<string[]>([]);
  // REQ: OBS-025 — what it looks like (pre-fills the name, pre-selects a suggested group) and
  // what it was set to be ('' = let Wayline guess).
  let identity = $state<S['DeviceIdentity'] | null>(null);
  let kind = $state('');
  const article = (p: string) => (/^[aeiou]/i.test(p) ? 'an' : 'a');
  const kinds = ['phone', 'tablet', 'laptop', 'desktop', 'tv', 'streaming', 'speaker', 'console', 'camera', 'doorbell', 'plug', 'bulb', 'thermostat', 'hub', 'vacuum', 'printer', 'nas', 'network', 'appliance', 'wearable', 'car', 'other', 'unknown'];
  let busy = $state(false);
  // The form appears only once its data is in, so a slow load can't wipe what was typed.
  let loading = $state(false);
  let error = $state('');
  let done = $state('');

  const canEdit = $derived(session.user?.role === 'admin' || session.user?.role === 'operator');

  function close() {
    open = false;
  }

  function outside(e: MouseEvent) {
    if (open && root && !root.contains(e.target as Node)) open = false;
  }

  function key(e: KeyboardEvent) {
    if (e.key === 'Escape') open = false;
  }

  /** REQ: FLT-017 — "Add to group…" for a workload: its groups, then a dry run, then a rule. */
  async function editWorkload() {
    open = false;
    editing = 'workload';
    error = '';
    done = '';
    preview = null;
    loading = true;
    try {
      groups = (await api.groups()).items;
      wGroup = workload?.group ?? '';
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  async function previewWorkload() {
    if (!workload || !wGroup) return;
    busy = true;
    error = '';
    try {
      preview = await api.putWorkloadGroup(workload.name, wGroup, true);
    } catch (e) {
      error = e instanceof ApiError && e.hint ? `${e.message} ${e.hint}` : e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  async function saveWorkload(ev: SubmitEvent) {
    ev.preventDefault();
    if (!workload || !wGroup) return;
    busy = true;
    error = '';
    try {
      await api.putWorkloadGroup(workload.name, wGroup);
      done = `Saved. ${workload.name}'s next query uses ${wGroup}.`;
      void loadWorkloads(true);
      onchanged?.(workload.name);
    } catch (e) {
      error = e instanceof ApiError && e.hint ? `${e.message} ${e.hint}` : e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  async function edit(mode: 'name' | 'groups') {
    open = false;
    editing = mode;
    error = '';
    done = '';
    loading = true;
    try {
      // REQ: API-010 (T8.6) — suggest the name the device gave DHCP, the router, or mDNS.
      const [c, g, leases, id] = await Promise.all([
        api.clients(),
        api.groups(),
        api.dhcpLeases().catch(() => null),
        api.identity(ip).catch(() => null),
      ]);
      groups = g.items;
      existing = c.items.find((x) => x.match.includes(ip)) ?? null;
      identity = id;
      const suggested = leases?.items.find((l) => l.ip === ip)?.hostname;
      // A guess only pre-fills the form (owner, 2026-10-09): it never becomes a name by itself.
      const guess = id?.available && id.level !== 'unknown' ? (id.product ?? undefined) : undefined;
      newName = existing?.name ?? name ?? suggested ?? guess ?? '';
      chosen = existing ? [...existing.groups] : ['default'];
      if (mode === 'groups' && id?.suggestedGroup && !chosen.includes(id.suggestedGroup)) {
        chosen = [id.suggestedGroup, ...chosen.filter((x) => x !== 'default')];
      }
      kind = existing?.kind ?? '';
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  function toggle(g: string) {
    chosen = chosen.includes(g) ? chosen.filter((x) => x !== g) : [...chosen, g];
  }

  /** REQ: OBS-024 — the device change as a dry run, replayed over the query log. */
  async function simulateChange(): Promise<S['Simulation'] | null | undefined> {
    const n = newName.trim();
    const r = await api.putClient(
      existing?.name ?? n,
      { name: n, match: existing ? existing.match : [ip], groups: chosen.length ? chosen : ['default'] },
      true,
      'true',
    );
    return r.simulation;
  }

  async function save(ev: SubmitEvent) {
    ev.preventDefault();
    const n = newName.trim();
    if (!n) {
      error = 'Give the device a name.';
      return;
    }
    busy = true;
    error = '';
    try {
      const target = existing?.name ?? n;
      const r = await api.putClient(target, {
        name: n,
        match: existing ? existing.match : [ip],
        groups: chosen.length ? chosen : ['default'],
        kind: kind || undefined,
      });
      done =
        r.recentQueries > 0
          ? `Saved. ${r.recentQueries} recent queries now show “${n}”.`
          : `Saved. Queries from ${ip} now show “${n}”.`;
      onchanged?.(n);
    } catch (e) {
      error = e instanceof ApiError && e.hint ? `${e.message} ${e.hint}` : e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }
</script>

<svelte:window onclick={outside} onkeydown={key} />

<span class="chip" bind:this={root}>
  <button
    class="link chip-button"
    title={tip}
    aria-haspopup="menu"
    aria-expanded={open}
    data-testid={workload ? 'workload-chip' : undefined}
    onclick={(e) => {
      e.stopPropagation();
      open = !open;
    }}
    >{#if workload}<span class="glyph" aria-label="Kubernetes workload"><Icon name="workload" size={14} /></span>{/if}{display ?? label}</button
  >
  {#if open}
    <span class="menu" role="menu" aria-label={`Device ${ip}`}>
      {#if canEdit && workload}
        <button role="menuitem" disabled title="Kubernetes names workloads">Name this device… <span class="muted small">(named by Kubernetes)</span></button>
        <button role="menuitem" onclick={editWorkload}>Add to group…</button>
      {:else if canEdit}
        <button role="menuitem" onclick={() => edit('name')}>Name this device…</button>
        <button role="menuitem" onclick={() => edit('groups')}>Add to group…</button>
      {/if}
      <a role="menuitem" href={href('/queries', { client: workload ? workload.name : ip })} onclick={close}>Show queries</a>
    </span>
  {/if}
</span>

{#if editing === 'workload' && workload}
  <Drawer title="Put the workload in a group" onclose={() => (editing = null)}>
    {#if loading}
      <p class="muted" role="status" aria-live="polite">Loading…</p>
    {:else}
      <form class="stack" onsubmit={saveWorkload} data-testid="workload-group-form">
        <p class="muted small">
          <b>{workload.name}</b> is a Kubernetes workload: its name comes from Kubernetes.
          {#if workload.group}Its group is {workload.group} now (set by its {groupFromText[workload.groupFrom] ?? workload.groupFrom}).{:else}It has no
            group of its own now: its network's group applies.{/if} This adds a rule for exactly this workload; a <code>wayline.io/group</code> label on its pods or namespace still
          wins, and is the way to do it from Git.<HelpButton id="kubernetes-workloads" />
        </p>
        <label>
          Group
          <select bind:value={wGroup} onchange={() => (preview = null)} aria-label="Group">
            <option value="" disabled>Choose a group</option>
            {#each groups as g (g.name)}<option value={g.name}>{g.name}</option>{/each}
          </select>
        </label>
        {#if preview}
          <div class="notice" data-testid="workload-dry-run">
            <p class="impact">{preview.impact}</p>
            {#if preview.keepInGit}<pre class="small">{preview.keepInGit}</pre>{/if}
          </div>
        {/if}
        {#if error}<p class="notice bad" role="alert">{error}</p>{/if}
        {#if done}<p class="notice ok" role="status">{done}</p>{/if}
        <div class="row">
          {#if !preview}
            <button type="button" class="primary" disabled={busy || !wGroup} onclick={previewWorkload}>{busy ? 'Checking…' : 'Preview'}</button>
          {:else}
            <button type="submit" class="primary" disabled={busy || !!done}>{busy ? 'Saving…' : 'Save'}</button>
          {/if}
          <button type="button" onclick={() => (editing = null)}>Close</button>
        </div>
      </form>
    {/if}
  </Drawer>
{:else if editing === 'name' || editing === 'groups'}
  <Drawer title={editing === 'name' ? 'Name this device' : 'Add to a group'} onclose={() => (editing = null)}>
    {#if loading}
      <p class="muted" role="status" aria-live="polite">Loading…</p>
    {:else if existing && existing.source === 'file'}
      <p class="notice">
        <b>{existing.name}</b> is defined in the configuration file, so it's changed there, not here.
      </p>
    {:else}
      <form class="stack" onsubmit={save}>
        <p class="muted small">
          Queries from <code>{ip}</code> will show this name everywhere, including past ones. The device is
          recognized by {existing ? existing.match.join(', ') : ip}.
        </p>
        <label>
          Name
          <input name="device-name" bind:value={newName} placeholder="Living room TV" maxlength="64" required />
        </label>
        <HelpButton id="device-name" />
        {#if identity?.available && identity.level !== 'unknown' && identity.product && identity.source !== 'override'}
          <p class="muted small" data-testid="identity-suggestion">
            Looks like {article(identity.product)} {identity.product} ({identity.level}).
            {#if identity.suggestedGroup}The {identity.suggestedGroup} group asks for this kind of device.{/if}
          </p>
        {/if}
        <label>
          What it is
          <select bind:value={kind} aria-label="What it is">
            <option value="">Let Wayline guess</option>
            {#each kinds as k (k)}<option value={k}>{k === 'unknown' ? 'unknown (stop guessing)' : k}</option>{/each}
          </select>
        </label>
        <fieldset>
          <legend>Groups <span class="muted small">(first one's settings apply)</span><HelpButton id="device-groups" /></legend>
          {#each groups as g (g.name)}
            <label class="check"><input type="checkbox" checked={chosen.includes(g.name)} onchange={() => toggle(g.name)} /> {g.name}</label>
          {/each}
        </fieldset>
        {#if newName.trim()}
          <ChangePreview
            highlight="blocked"
            device={newName.trim()}
            name="any site"
            sentence={`Queries from ${ip} will show “${newName.trim()}”, past ones included, and get the lists of ${chosen.length ? chosen.join(', ') : 'default'}.`}
            simulate={simulateChange}
          />
        {/if}
        {#if error}<p class="notice bad" role="alert">{error}</p>{/if}
        {#if done}<p class="notice ok" role="status">{done}</p>{/if}
        <div class="row">
          <button type="submit" class="primary" disabled={busy}>{busy ? 'Saving…' : 'Save'}</button>
          <button type="button" onclick={() => (editing = null)}>Close</button>
        </div>
      </form>
    {/if}
  </Drawer>
{/if}

<style>
  .impact {
    margin: 0;
  }
  .chip {
    position: relative;
    display: inline-block;
  }
  .chip-button {
    font: inherit;
    padding: 0;
  }
  .glyph {
    display: inline-flex;
    vertical-align: -2px;
    margin-right: 3px;
    color: var(--accent, currentColor);
  }
  .menu button:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .menu {
    position: absolute;
    z-index: 15;
    top: 100%;
    left: 0;
    margin-top: 4px;
    display: flex;
    flex-direction: column;
    min-width: 180px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 6px 18px rgb(0 0 0 / 18%);
    padding: 4px;
  }
  .menu button,
  .menu a {
    text-align: left;
    padding: 6px 10px;
    border: 0;
    background: none;
    color: var(--text);
    font: inherit;
    border-radius: 6px;
    cursor: pointer;
    white-space: nowrap;
  }
  .menu button:hover,
  .menu a:hover,
  .menu button:focus-visible,
  .menu a:focus-visible {
    background: var(--hover, rgb(127 127 127 / 12%));
  }
  .stack {
    display: grid;
    gap: 12px;
  }
  fieldset {
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 8px 12px;
  }
  .check {
    display: flex;
    gap: 8px;
    align-items: center;
    font-weight: normal;
  }
</style>
