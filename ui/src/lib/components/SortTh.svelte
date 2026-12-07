<script lang="ts" generics="K extends string">
  // REQ: API-005 (ADR-246, GitHub issue #152) — accessible sortable table column header.
  import type { Snippet } from 'svelte';
  import type { SortState } from '../sort';

  let {
    key,
    label,
    sort,
    onsort,
    num = false,
    title,
    children,
  }: {
    key: K;
    label: string;
    sort: SortState<K>;
    onsort: (key: K) => void;
    num?: boolean;
    title?: string;
    children?: Snippet;
  } = $props();

  const active = $derived(sort?.key === key);
  const dir = $derived(active ? sort?.dir : undefined);
</script>

<th
  class:num
  {title}
  aria-sort={active ? (dir === 'asc' ? 'ascending' : 'descending') : 'none'}
>
  <span class="sort-head" class:num>
    <button type="button" class="sort-btn" class:active onclick={() => onsort(key)}>
      <span>{label}</span>
      <span class="sort-ind" aria-hidden="true">{active ? (dir === 'asc' ? '▲' : '▼') : '↕'}</span>
    </button>
    {@render children?.()}
  </span>
</th>

<style>
  .sort-head {
    display: inline-flex;
    align-items: center;
    gap: 2px;
  }
  .sort-head.num {
    justify-content: flex-end;
  }
  .sort-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    border: 0;
    background: none;
    padding: 0;
    margin: 0;
    min-height: 0;
    font: inherit;
    color: inherit;
    cursor: pointer;
    text-align: start;
  }
  .sort-btn:hover {
    color: var(--text);
  }
  .sort-ind {
    font-size: 10px;
    opacity: 0.45;
  }
  .sort-btn.active .sort-ind,
  .sort-btn:hover .sort-ind {
    opacity: 1;
    color: var(--accent);
  }
</style>
