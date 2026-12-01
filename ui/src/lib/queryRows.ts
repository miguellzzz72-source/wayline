// REQ: API-010, OBS-001 (ADR-231) — what the query log's page does with rows it holds.

/** The part of a query-log row a rename looks at. */
export type NamedRow = { client: string; clientName?: string | null; byClientId?: boolean };

/**
 * A rename shows at once in the live view's rows: every row whose address is `ip` takes `name`.
 */
export function relabelRows<T extends NamedRow>(rows: T[], ip: string, name: string): T[] {
  return rows.map((x) => (x.client === ip ? { ...x, clientName: name } : x));
}
