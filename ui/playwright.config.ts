import { defineConfig, devices } from '@playwright/test';

// REQ: API-005 — T3.9 acceptance: the Playwright suite runs the real binary (`server.mjs`).
// Build first: `cargo build -p wayline` and `npm run build` (or set WAYLINE_BIN).
export default defineConfig({
  testDir: 'tests/e2e',
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  // Shared CI runners stall for seconds at a time (page loads, Argon2 sign-ins); 5 s flaked.
  expect: { timeout: process.env.CI ? 15_000 : 5_000 },
  // `github` turns failures into annotations (readable without the job log).
  reporter: process.env.CI ? [['list'], ['github'], ['html', { open: 'never' }]] : 'list',
  use: {
    baseURL: 'http://127.0.0.1:18054',
    trace: 'retain-on-failure',
  },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }],
  webServer: {
    command: 'node tests/e2e/server.mjs',
    url: 'http://127.0.0.1:18054/livez',
    reuseExistingServer: false,
    timeout: 60_000,
    stdout: 'pipe',
    stderr: 'pipe',
  },
});
