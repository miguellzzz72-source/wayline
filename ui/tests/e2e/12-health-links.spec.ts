// REQ: OBS-040, OBS-033 — a link that comes from the server's data (a change's "Look", a check's, a chart marker's, the health
// panel's) is a link only when it is one of the app's own pages: a path of the router's table (App.svelte registers it) with
// at most a plain query. Anything else (a page the app has not got, the wall and the display, an extra path segment, a fragment,
// a scheme, odd characters) is shown as text and followed by nothing. Without a browser, like 5-markers.spec.ts.
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { appLink, registerRoutes } from '../../src/lib/routes';

const UI = resolve(import.meta.dirname, '../..');
const ROUTES = ['/', '/health', '/traffic', '/queries', '/clients', '/settings', '/cluster', '/upstreams', '/alerts'];

test('obs_040 a server link to a page of the app is a link, with a plain query', () => {
  registerRoutes(ROUTES);
  for (const ok of [
    '#/',
    '#/health',
    '#/queries',
    '#/queries?status=rate_limited&from=-5m',
    '#/queries?rcode=SERVFAIL&from=-5m',
    '#/settings?tab=system',
    '#/clients?device=aa:bb:cc:dd:ee:ff&view=rhythm',
    '#/cluster?tab=rollouts',
    '#/queries?client=2001:db8::1&name=example.com&match=suffix',
    '#/queries?name=caf%C3%A9.example',
  ]) expect(appLink(ok), ok).toBe(ok);
});

test('obs_040 a server link that is not a page of the app is not a link', () => {
  registerRoutes(ROUTES);
  for (const bad of [
    '#/nope', // no such page
    '#/display?code=abc', // the wall's display is not a page of the router's table
    '#/wall',
    '#/settings/extra', // an extra path segment
    '#/queries/',
    '#//queries',
    '#/queries/../settings',
    '#/Queries', // the path is exact
    '#/queries#frag', // a fragment
    '#/queries?a=<b>', // characters outside a plain query
    '#/queries?a=1\n',
    '#/queries?a=\u202e1',
    '#/queries?' + 'x'.repeat(300),
    '#/queries?',
    '#queries',
    '/queries',
    'https://example.invalid/',
    'javascript:alert(1)',
    'data:text/html,x',
    '#/components/schemas/OverviewAnswer',
    '',
    ' #/queries',
  ]) expect(appLink(bad), JSON.stringify(bad)).toBeNull();
  expect(appLink(null)).toBeNull();
  expect(appLink(undefined)).toBeNull();
  // Before the app has registered its pages nothing is a link.
  registerRoutes([]);
  expect(appLink('#/queries')).toBeNull();
});

test('obs_040 the app registers the paths of its own table, and the wall and the display are not among them', () => {
  const src = readFileSync(resolve(UI, 'src/App.svelte'), 'utf8');
  expect(src).toContain('registerRoutes(pages.map((p) => p.path))');
  const paths = [...src.matchAll(/\{ path: '(\/[a-z-]*)', label:/g)].map((m) => m[1]);
  expect(paths.length).toBeGreaterThanOrEqual(19);
  expect(paths).toContain('/health');
  for (const p of paths) expect(['/display', '/wall'], p).not.toContain(p);
  registerRoutes(paths);
  for (const p of paths) expect(appLink(`#${p}`), p).toBe(`#${p}`);
  expect(appLink('#/wall')).toBeNull();
  expect(appLink('#/display?code=x')).toBeNull();
});

test('obs_040 every place that follows a server link asks the one rule', () => {
  const must: [string, string][] = [
    ['src/pages/ServiceHealth.svelte', 'appLink('],
    ['src/lib/dash/SmoothChart.svelte', 'appLink('],
    ['src/lib/components/Chart.svelte', 'appLink('],
    ['src/lib/components/HealthIcon.svelte', 'appLink('],
    ['src/lib/components/DeviceTimeline.svelte', 'appLink('],
    ['src/pages/Settings.svelte', 'appLink('],
  ];
  for (const [file, what] of must) expect(readFileSync(resolve(UI, file), 'utf8'), file).toContain(what);
});
