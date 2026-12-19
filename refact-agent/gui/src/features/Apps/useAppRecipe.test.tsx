import { afterEach, describe, expect, it } from "vitest";
import { http, HttpResponse } from "msw";
import type { AppStore } from "../../app/store";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { screen, render, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { useAppRecipe } from "./useAppRecipe";

function Host({ args, valid }: { args: boolean; valid: () => boolean }) {
  const { requestRecipe, recipePrompt } = useAppRecipe(
    "test-explorer",
    "revision-7",
  );
  return (
    <>
      <button onClick={() => requestRecipe("tests.run", args, valid)}>
        Request
      </button>
      {recipePrompt}
    </>
  );
}
const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
});
async function setup(
  authorization = "approved",
  args = false,
  valid = () => true,
  receiptRevision = 3,
  exitCode: number | null = 0,
) {
  const bodies: unknown[] = [];
  const catalog = {
    catalog_revision: 7,
    definitions: [
      {
        definition: {
          schema_version: 1,
          id: "tests.run",
          revision: 3,
          owner: { kind: "project" },
          enabled: true,
          description: "Tests",
          trigger: { kind: "schedule" },
          action: {
            kind: "legacy",
            action: { kind: "command", argv: ["npm", "test"] },
          },
          deliveries: [],
          lifecycle: { kind: "on_demand" },
          policy: {},
        },
        status: {
          authorization,
          execution: null,
          freshness: null,
          delivery: null,
        },
        capabilities: { desired_control: ["run_now"] },
      },
    ],
  };
  const bus = catalogEventBus({ "scheduler.automation": catalog });
  server.use(
    http.post(
      "*/v1/scheduler/automation/tests.run/control",
      async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json({
          catalog_revision: 7,
          definition_id: "tests.run",
          revision: receiptRevision,
          run_id: "run-3",
          outcome: { kind: "command", exit_code: exitCode },
        });
      },
    ),
  );
  const { user, store } = render(<Host args={args} valid={valid} />, {
    preloadedState: {
      config: {
        host: "web",
        lspUrl: "http://127.0.0.1:8123",
        lspPort: 8123,
        apiKey: "test",
        themeProps: {},
      },
    },
  });
  stores.push(store);
  store.dispatch(startEventBus());
  await user.click(screen.getByRole("button", { name: "Request" }));
  const button = await screen.findByRole("button", { name: "Review recipe" });
  await waitFor(() => expect(button).toBeEnabled());
  await user.click(button);
  expect(await screen.findByText(/"npm"/)).toBeVisible();
  expect(bodies).toEqual([]);
  return {
    user,
    bus,
    catalog,
    bodies,
    run: screen.getByRole("button", { name: "Run once" }),
  };
}

describe("Native App recipe review", () => {
  it("runs only the reviewed definition after an explicit decision", async () => {
    const { user, bodies, run } = await setup();
    await user.click(run);
    expect(
      await screen.findByText(/Run run-3 · Command exit code: 0/),
    ).toBeVisible();
    expect(bodies).toEqual([
      {
        operation: "run_with_receipt",
        expected_catalog_revision: 7,
        expected_revision: 3,
      },
    ]);
    expect(screen.queryByRole("button", { name: "Run once" })).toBeNull();
  });
  it("refuses App arguments rather than silently running a different recipe", async () => {
    const { run, bodies } = await setup("approved", true);
    expect(run).toBeDisabled();
    expect(screen.getByText(/App supplied arguments/)).toBeVisible();
    expect(bodies).toEqual([]);
  });
  it("refuses a stale viewer at confirmation time", async () => {
    const { user, run, bodies } = await setup("approved", false, () => false);
    await user.click(run);
    expect(await screen.findByText(/App view changed/)).toBeVisible();
    expect(bodies).toEqual([]);
  });
  it("does not report a different revision as the reviewed run", async () => {
    const { user, run, bodies } = await setup("approved", false, () => true, 4);
    await user.click(run);
    expect(
      await screen.findByText(/mismatched execution receipt/),
    ).toBeVisible();
    expect(bodies).toHaveLength(1);
  });
  it("shows a nonzero command exit with its run ID, not a test count", async () => {
    const { user, run, bodies } = await setup(
      "approved",
      false,
      () => true,
      3,
      7,
    );
    await user.click(run);
    expect(
      await screen.findByText(
        /Run run-3 · Command exit code: 7. This is not a test count/,
      ),
    ).toBeVisible();
    expect(bodies).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Run once" })).toBeNull();
  });
  it("retains the receipt ID without claiming success if the exit code is unavailable", async () => {
    const { user, run, bodies } = await setup(
      "approved",
      false,
      () => true,
      3,
      null,
    );
    await user.click(run);
    expect(
      await screen.findByText(/Run run-3 · Unknown execution outcome/),
    ).toBeVisible();
    expect(bodies).toHaveLength(1);
  });
  it("does not elevate an unapproved definition", async () => {
    const { run, bodies } = await setup("needs_approval");
    expect(run).toBeDisabled();
    expect(bodies).toEqual([]);
  });
  it("refuses a replacement arriving during review", async () => {
    const { run, bus, catalog, bodies } = await setup();
    expect(run).toBeEnabled();
    bus.update(
      "scheduler.automation",
      { ...catalog, catalog_revision: 8 },
      "snapshot",
    );
    expect(await screen.findByText(/definitions changed/)).toBeVisible();
    expect(run).toBeDisabled();
    expect(bodies).toEqual([]);
  });
});
