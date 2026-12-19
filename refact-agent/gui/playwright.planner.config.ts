import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "./tests/live",
  testMatch: [
    "planner-live.spec.ts",
    "chat-settings-live.spec.ts",
    "apps-live.spec.ts",
  ],
  workers: 1,
  timeout: 120_000,
  expect: { timeout: 12_000 },
  use: {
    serviceWorkers: "block",
    viewport: { width: 1500, height: 950 },
    launchOptions: {
      executablePath: process.env.REFACT_TEST_CHROMIUM,
      args: ["--disable-background-networking", "--no-proxy-server"],
    },
  },
});
