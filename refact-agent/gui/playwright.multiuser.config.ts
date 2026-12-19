import { defineConfig } from "@playwright/test";
import planner from "./playwright.planner.config";

export default defineConfig(planner, {
  testMatch: ["**/multiuser*.spec.ts", "**/collaboration*.spec.ts"],
  retries: 0,
  use: {
    actionTimeout: 15_000,
    navigationTimeout: 30_000,
    trace: "off",
    video: "off",
    screenshot: "off",
  },
});
