import {
  test,
  expect,
  type BrowserContext,
  type Route,
} from "@playwright/test";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { resolve } from "node:path";

type OwnedEngine = {
  origin: string;
  mount: string;
  callsUrl: string | null;
  /**
   * Collaboration lanes only: gracefully restarts the same project state on a
   * fresh loopback port and re-points every restricted browser context to it.
   */
  restart: () => Promise<OwnedEngine>;
};

type Restriction = (route: Route) => Promise<void>;
const restricted = new Map<BrowserContext, Restriction>();

export async function restrictToEngine(
  context: BrowserContext,
  origin: string,
) {
  const previous = restricted.get(context);
  // Replace only this fixture's own handler; tests may own other routes.
  if (previous) await context.unroute("**/*", previous);
  else context.once("close", () => restricted.delete(context));
  const handler: Restriction = (route) =>
    new URL(route.request().url()).origin === origin
      ? route.continue()
      : route.abort();
  restricted.set(context, handler);
  await context.route("**/*", handler);
}

// REFACT_TEST_BINARY, REFACT_TEST_BINARY_SHA256, REFACT_TEST_GUI_SHA256 are mandatory.
export const live = test.extend<{
  appTools: boolean;
  chatSettings: boolean;
  collaboration: boolean;
  dialog: boolean;
  daemon: boolean;
  multiuser: boolean;
  engine: OwnedEngine;
  origin: string;
}>({
  appTools: [false, { option: true }],
  chatSettings: [false, { option: true }],
  collaboration: [false, { option: true }],
  multiuser: [false, { option: true }],
  dialog: [false, { option: true }],
  daemon: [false, { option: true }],
  engine: async (
    {
      context,
      appTools,
      chatSettings,
      collaboration,
      multiuser,
      dialog,
      daemon,
    },
    use,
  ) => {
    const child = spawn(
      "python3",
      [
        resolve("tests/live/planner_engine.py"),
        ...(appTools ? ["--app-tools"] : []),
        ...(chatSettings ? ["--chat-settings"] : []),
        ...(multiuser ? ["--multiuser"] : []),
        ...(collaboration ? ["--collaboration"] : []),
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
      const lines = createInterface({ input: child.stdout })[
        Symbol.asyncIterator
      ]();
      const announced = async (label: string) => {
        const { value, done } = await lines.next();
        expect(done, label).toBeFalsy();
        const engine = JSON.parse(value as string) as Omit<
          OwnedEngine,
          "restart"
        >;
        expect(engine.origin).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
        expect(engine.mount).toMatch(
          daemon ? /^\/p\/[a-zA-Z0-9_-]+\/$/u : /^\/$/u,
        );
        return engine;
      };
      const restart = async (): Promise<OwnedEngine> => {
        expect(collaboration, "only collaboration lanes restart").toBe(true);
        child.stdin.write("restart\n");
        const next = await announced("owned engine failed to restart");
        await Promise.all(
          [...restricted.keys()].map((owned) =>
            restrictToEngine(owned, next.origin),
          ),
        );
        return { ...next, restart };
      };
      const engine = await announced("owned engine failed to start");
      await restrictToEngine(context, engine.origin);
      await use({ ...engine, restart });
    } finally {
      child.stdin.end();
      expect(await exited).toBe(0);
    }
  },
  origin: async ({ engine }, use) => {
    await use(engine.origin);
  },
});
