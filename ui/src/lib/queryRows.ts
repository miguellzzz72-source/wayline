// REQ: API-010, OBS-001 (ADR-231) — what the query log's page does with rows it holds.

/** The part of a query-log row a rename looks at. */
export type NamedRow = { client: string; clientName?: string | null; byClientId?: boolean };

/**
 * A rename shows at once in the live view's rows: every row whose address is `ip` takes `name`, except
 * the rows of a device recognized by client ID. Those show the device's name whatever address the
 * query came from (the address is often a proxy's), so naming that address is no business of theirs.
 */
export function relabelRows<T extends NamedRow>(rows: T[], ip: string, name: string): T[] {
  return rows.map((x) => (x.client === ip && !x.byClientId ? { ...x, clientName: name } : x));
}
