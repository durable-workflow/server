import { defineConfig, devices } from '@playwright/test';

/**
 * End-to-end tests for the Waterline UI (server#1691). They drive the UI a
 * real Server serves under /ops/waterline behind an nginx proxy, with runs
 * from Python and Go workers. scripts/ci/waterline-e2e.sh starts the stack.
 */
const baseURL = process.env.WATERLINE_E2E_BASE_URL ?? 'http://localhost:8080/ops/waterline/';
const results = process.env.WATERLINE_E2E_RESULTS_DIR ?? '/results';

export default defineConfig({
  testDir: './tests',
  outputDir: `${results}/test-results`,
  timeout: 60_000,
  expect: { timeout: 15_000 },
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  workers: 2,
  reporter: [
    ['list'],
    ['html', { outputFolder: `${results}/report`, open: 'never' }],
    ['json', { outputFile: `${results}/results.json` }],
  ],
  use: {
    baseURL,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    acceptDownloads: true,
  },
  projects: [
    { name: 'setup', testMatch: /auth\.setup\.ts$/ },
    { name: 'chromium', use: { ...devices['Desktop Chrome'] }, dependencies: ['setup'], testIgnore: /auth\.setup\.ts$/ },
    // Browsers differ in which session cookie they keep.
    { name: 'firefox', use: { ...devices['Desktop Firefox'] }, testMatch: /browsers\.spec\.ts$/ },
    { name: 'webkit', use: { ...devices['Desktop Safari'] }, testMatch: /browsers\.spec\.ts$/ },
  ],
});
