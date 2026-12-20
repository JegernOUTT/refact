import { defineConfig } from "@playwright/test";
import planner from "./playwright.planner.config";

// Live Python browser, feeds and desktop suite (tests/live/automation.spec.ts). Every test
// starts its own loopback engine through tests/live/automation_provider.py and never attaches
// to a running workspace, display or browser profile. From refact-agent/gui, with a
// same-checkout build of refact-lsp and its embedded GUI:
//   export REFACT_TEST_BINARY=… REFACT_TEST_BINARY_SHA256=… REFACT_TEST_GUI_SHA256=…
//   node_modules/.bin/playwright test -c playwright.automation.config.ts
// Optional: REFACT_TEST_CHROMIUM (Playwright and engine browser), REFACT_TEST_CHROME (engine
// browser only), REFACT_TEST_CHROME_SANDBOX=0, REFACT_AUTOMATION_DESKTOP=1 (private Xvfb),
// REFACT_AUTOMATION_CHECKOUT=<checkout without .refact/>, REFACT_AUTOMATION_INDEXING=1.
export default defineConfig(planner, {
  testMatch: ["automation.spec.ts"],
  retries: 0,
  timeout: 360_000,
  expect: { timeout: 20_000 },
  use: {
    actionTimeout: 20_000,
    navigationTimeout: 30_000,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
    video: "off",
  },
});
