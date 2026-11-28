import { test, expect } from "@playwright/test";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { resolve } from "node:path";

type OwnedEngine = { origin: string; callsUrl: string | null };

// REFACT_TEST_BINARY, REFACT_TEST_BINARY_SHA256, REFACT_TEST_GUI_SHA256 are mandatory.
export const live = test.extend<{
  chatSettings: boolean;
  engine: OwnedEngine;
  origin: string;
}>({
  chatSettings: [false, { option: true }],
  engine: async ({ context, chatSettings }, use) => {
    const child = spawn(
      "python3",
      [
        resolve("tests/live/planner_engine.py"),
        ...(chatSettings ? ["--chat-settings"] : []),
      ],
      { stdio: ["pipe", "pipe", "inherit"] },
    );
    const exited = new Promise<number | null>((done, reject) => {
      child.once("error", reject);
      child.once("exit", done);
    });
    try {
      const { value, done } = await createInterface({ input: child.stdout })
        [Symbol.asyncIterator]()
        .next();
      expect(done, "owned engine failed to start").toBeFalsy();
      const engine = JSON.parse(value as string) as OwnedEngine;
      expect(engine.origin).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
      await context.route("**/*", (route) =>
        new URL(route.request().url()).origin === engine.origin
          ? route.continue()
          : route.abort(),
      );
      await use(engine);
    } finally {
      child.stdin.end();
      expect(await exited).toBe(0);
    }
  },
  origin: async ({ engine }, use) => {
    await use(engine.origin);
  },
});
