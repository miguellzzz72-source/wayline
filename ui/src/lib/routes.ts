// REQ: OBS-040, OBS-033 — the one rule for a link that comes from the server's data (a change's "Look", a check's, a chart
// marker's, the health panel's): it is a link only when it is a page of the app's own router table, with at most a plain query.
// Anything else is text. App.svelte registers the paths of its table once, at start.

/** The paths of the app's own pages (`#/health`, ...), as the router's table names them. */
let known: ReadonlySet<string> = new Set();

/** The longest query a link may carry. */
const QUERY_MAX = 200;
/** The characters of a plain query: what the pages write into their own addresses. */
const PLAIN = /^[A-Za-z0-9_.~:,;=&%+@/-]+$/;

export function registerRoutes(paths: readonly string[]): void {
  known = new Set(paths);
}

/** The address when it is a page of the app, else `null`: nothing else is ever put in an `href` or followed. */
export function appLink(href: string | null | undefined): string | null {
  if (typeof href !== 'string' || !href.startsWith('#')) return null;
  const at = href.indexOf('?');
  const path = at < 0 ? href.slice(1) : href.slice(1, at);
  if (!known.has(path)) return null;
  if (at < 0) return href;
  const query = href.slice(at + 1);
  return query.length > 0 && query.length <= QUERY_MAX && PLAIN.test(query) ? href : null;
}
