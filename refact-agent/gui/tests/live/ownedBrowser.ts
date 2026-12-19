import { test, expect, type BrowserContext } from "@playwright/test";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { resolve } from "node:path";

type OwnedEngine = { origin: string; mount: string; callsUrl: string | null };

export async function restrictToEngine(
  context: BrowserContext,
  origin: string,
) {
  await context.route("**/*", (route) =>
    new URL(route.request().url()).origin === origin
      ? route.continue()
      : route.abort(),
  );
}

// REFACT_TEST_BINARY, REFACT_TEST_BINARY_SHA256, REFACT_TEST_GUI_SHA256 are mandatory.
export const live = test.extend<{
  appTools: boolean;
  chatSettings: boolean;
  dialog: boolean;
  daemon: boolean;
  multiuser: boolean;
  engine: OwnedEngine;
  origin: string;
}>({
  appTools: [false, { option: true }],
  chatSettings: [false, { option: true }],
  multiuser: [false, { option: true }],
  dialog: [false, { option: true }],
  daemon: [false, { option: true }],
  engine: async (
    { context, appTools, chatSettings, multiuser, dialog, daemon },
    use,
  ) => {
    const child = spawn(
      "python3",
      [
        resolve("tests/live/planner_engine.py"),
        ...(appTools ? ["--app-tools"] : []),
        ...(chatSettings ? ["--chat-settings"] : []),
        ...(multiuser ? ["--multiuser"] : []),
        ...(dialog ? ["--dialog"] : []),
        ...(daemon ? ["--daemon"] : []),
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
      expect(engine.mount).toMatch(
        daemon ? /^\/p\/[a-zA-Z0-9_-]+\/$/u : /^\/$/u,
      );
      await restrictToEngine(context, engine.origin);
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
