// REQ: API-005 (ADR-246, GitHub issue #152) — lightweight client-side column sorting helper.

export type SortDir = 'asc' | 'desc';
export type SortState<K extends string> = { key: K; dir: SortDir } | null;

export function toggleSort<K extends string>(
  cur: SortState<K>,
  key: K,
  defaultDir: SortDir = 'asc',
): SortState<K> {
  if (cur?.key === key) return { key, dir: cur.dir === 'asc' ? 'desc' : 'asc' };
  return { key, dir: defaultDir };
}

export function sortBy<T, K extends string>(
  items: readonly T[],
  state: SortState<K>,
  getters: Record<K, (row: T) => string | number | boolean | null | undefined>,
): T[] {
  if (!state) return [...items];
  const get = getters[state.key];
  const mult = state.dir === 'asc' ? 1 : -1;
  return [...items].sort((a, b) => {
    const va = get(a);
    const vb = get(b);
    if (va == null && vb == null) return 0;
    if (va == null) return 1;
    if (vb == null) return -1;
    if (typeof va === 'number' && typeof vb === 'number') return (va - vb) * mult;
    if (typeof va === 'boolean' && typeof vb === 'boolean') return (Number(va) - Number(vb)) * mult;
    return (
      String(va).localeCompare(String(vb), undefined, { numeric: true, sensitivity: 'base' }) * mult
    );
  });
}
