// REQ: OBS-040, API-005 — the chart colours of the Service health page (a node's or an upstream's identity, `--cat-1` to `--cat-4`,
// and the latency ramp, `--seq-1` to `--seq-3`) are at least 3:1 against the card they are drawn on, in the light theme, in
// the operating system's dark theme and in the web UI's own dark theme. Without a browser: the tokens are read from app.css.
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const css = readFileSync(resolve(import.meta.dirname, '../../src/app.css'), 'utf8');

/** The declarations of the block that starts with `selector {`, up to its closing brace. */
function block(selector: string): Map<string, string> {
  const at = css.indexOf(`${selector} {`);
  expect(at, `${selector} is in app.css`).toBeGreaterThanOrEqual(0);
  const body = css.slice(at + selector.length + 2, css.indexOf('}', at));
  return new Map([...body.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)].map((m) => [m[1], m[2].trim()]));
}

const channel = (v: number) => (v / 255 <= 0.03928 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4);
function luminance(hex: string): number {
  const m = /^#([0-9a-f]{6})$/i.exec(hex);
  expect(m, `${hex} is a six-digit colour`).not.toBeNull();
  const n = parseInt((m as RegExpExecArray)[1], 16);
  return 0.2126 * channel((n >> 16) & 255) + 0.7152 * channel((n >> 8) & 255) + 0.0722 * channel(n & 255);
}
const contrast = (a: string, b: string) => {
  const [x, y] = [luminance(a), luminance(b)];
  return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
};

const TOKENS = ['--cat-1', '--cat-2', '--cat-3', '--cat-4', '--seq-1', '--seq-2', '--seq-3'];

function everyColourIsReadable(selector: string) {
  const tokens = block(selector);
  const surface = tokens.get('--surface');
  expect(surface, 'the card colour').toBeDefined();
  for (const t of TOKENS) {
    expect(tokens.get(t), `${t} is defined`).toBeDefined();
    expect(contrast(tokens.get(t) as string, surface as string), `${t} on ${surface}`).toBeGreaterThanOrEqual(3);
  }
}

test('obs_040 api_005 every chart colour of the Service health page is at least 3:1 against its card in the light theme', () => {
  everyColourIsReadable(':root');
});

test('obs_040 api_005 every chart colour of the Service health page is at least 3:1 against its card in the system dark theme', () => {
  everyColourIsReadable(":root:not([data-theme='light'])");
});

test('obs_040 api_005 every chart colour of the Service health page is at least 3:1 against its card in the web UI dark theme', () => {
  everyColourIsReadable(":root[data-theme='dark']");
});

test('obs_040 api_005 the three places of the tokens agree with each other: the two dark ones are the same colours', () => {
  const a = block(":root:not([data-theme='light'])");
  const b = block(":root[data-theme='dark']");
  for (const t of [...TOKENS, '--surface']) expect(a.get(t), t).toBe(b.get(t));
});
