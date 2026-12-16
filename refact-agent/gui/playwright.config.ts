import { defineConfig, devices } from "@playwright/test";

const interactive =
  Boolean(process.env.PWTEST_WATCH) ||
  process.argv.some((arg) =>
    [
      "--ui",
      "--ui-host",
      "--ui-port",
      "test-server",
      "run-test-mcp-server",
    ].includes(arg.split("=", 1)[0]),
  );
const fixtureConfig = interactive
  ? ""
  : "--config tests/e2e/playwright.vite.config.ts";
const port = process.env.REFACT_E2E_PORT ?? "4173";
const baseURL = `http://127.0.0.1:${port}`;

export default defineConfig({
  testDir: "./tests/e2e",
  testIgnore: [
    "buddy-operator-live.spec.ts",
    "project-browser.spec.ts",
    "instantChatLuna.live.spec.ts",
  ],
  fullyParallel: true,
  retries: process.env.CI ? 2 : 0,
  reporter: process.env.CI ? "github" : "list",
  use: {
    baseURL,
    trace: "on-first-retry",
  },
  projects: [
    {
      name: "chromium",
      use: { ...devices["Desktop Chrome"] },
    },
  ],
  webServer: {
    command: `npm run test:e2e:serve -- ${fixtureConfig} --port ${port} --strictPort`,
    env: { NODE_ENV: "development" },
    url: `${baseURL}/tests/e2e/route-showcase.html`,
    reuseExistingServer:
      interactive && !process.env.CI && !process.env.REFACT_E2E_PORT,
    timeout: 120_000,
  },
});
