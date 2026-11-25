import { afterEach, describe, expect, it } from "vitest";
import { http, HttpResponse } from "msw";
import { render, screen } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import { HooksPanel } from "./HooksPanel";
import type {
  HookActivity,
  HookRegistration,
  HookSurface,
} from "../../../services/refact/hookSurface";

let stopBus: (() => void) | undefined;
afterEach(() => {
  stopBus?.();
  stopBus = undefined;
});

const renderPanel = () => {
  const view = render(<HooksPanel />, {
    preloadedState: {
      config: {
        host: "web",
        lspPort: 8001,
        engineServed: true,
        themeProps: { appearance: "dark" },
      },
    },
  });
  view.store.dispatch(startEventBus());
  stopBus = () => {
    view.store.dispatch(stopEventBus());
  };
  return view;
};

function installBus(snapshot: unknown) {
  const bus = coreBusFixture([{ topic: "catalog.hooks", payload: snapshot }]);
  server.use(...bus.handlers);
  return bus;
}

const registration = (
  overrides: Partial<HookRegistration> = {},
): HookRegistration => ({
  event: "PreToolUse",
  kind: "control",
  trust: "global",
  runs: true,
  blocked_reason: null,
  ...overrides,
});

const surface = (overrides: Partial<HookSurface> = {}): HookSurface => {
  const registrations = overrides.registrations ?? [];
  return {
    enabled: true,
    recent: [],
    runnable: registrations.filter((entry) => entry.runs).length,
    blocked: registrations.filter((entry) => !entry.runs).length,
    denials: 0,
    max_recursion_depth: 2,
    ...overrides,
    registrations,
    registered: registrations.length,
  };
};

const activity = (overrides: Partial<HookActivity> = {}): HookActivity => ({
  event: "PreToolUse",
  kind: "control",
  verdict: "allow",
  runs: [],
  run_count: 0,
  at_ms: 1_000,
  ...overrides,
});

describe("Hooks panel", () => {
  it("renders an authentication error rather than an empty success", async () => {
    server.use(
      http.get("*/v1/event-bus", () =>
        HttpResponse.json({ code: "unauthorized" }, { status: 401 }),
      ),
    );
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Hooks unavailable",
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Authentication is required",
    );
    expect(screen.queryByText("No hooks registered")).not.toBeInTheDocument();
  });

  it("distinguishes an empty snapshot from unavailable data", async () => {
    installBus(surface());
    renderPanel();
    expect(await screen.findByText("No hooks registered")).toBeInTheDocument();
    expect(
      screen.getByText("No recent hooks recorded for this project."),
    ).toBeInTheDocument();
  });

  it("shows a runnable hook with its event and trust", async () => {
    installBus(surface({ registrations: [registration()] }));
    renderPanel();
    expect(await screen.findByText("PreToolUse")).toBeInTheDocument();
    expect(screen.getByText("Control · Global")).toBeInTheDocument();
    expect(screen.getByText("Runs")).toBeInTheDocument();
  });

  it("renders an untrusted project registration and its blocked reason", async () => {
    installBus(
      surface({
        registrations: [
          registration(),
          registration({
            trust: "untrusted_project",
            runs: false,
            blocked_reason:
              "this project is not listed in hooks.trusted_projects, so this hook is never executed",
          }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByText("Never executed")).toBeInTheDocument();
    expect(
      screen.getByText(/not listed in hooks.trusted_projects/),
    ).toBeInTheDocument();
    expect(screen.getByText("Control · Untrusted project")).toBeInTheDocument();
    expect(
      screen.getByText(/2 registered · 1 run · 1 never executed/),
    ).toBeInTheDocument();
  });

  it("rejects a run attributed to an untrusted project", async () => {
    installBus({
      ...surface(),
      recent: [
        {
          ...activity(),
          run_count: 1,
          runs: [
            { trust: "untrusted_project", outcome: "allow", decided: false },
          ],
        },
      ],
    });
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "unreadable snapshot",
    );
  });

  it("updates recent activity on the same bus and explains deny precedence", async () => {
    const registrations = [registration()];
    const bus = installBus(surface({ registrations }));
    renderPanel();
    await screen.findByText("No recent hooks recorded for this project.");
    bus.push({
      topic: "catalog.hooks",
      payload: surface({
        registrations,
        denials: 1,
        recent: [
          activity({
            verdict: "deny",
            run_count: 2,
            runs: [
              { trust: "global", outcome: "allow", decided: false },
              { trust: "trusted_project", outcome: "deny", decided: true },
            ],
          }),
        ],
      }),
    });
    expect(await screen.findByLabelText("Deciding hook")).toHaveTextContent(
      "Trusted project hook decided this: Deny. Deny outranks every other answer.",
    );
    expect(
      screen.getByLabelText("Hooks that ran for PreToolUse"),
    ).toHaveTextContent("Global hook returned Allow");
    expect(screen.getByLabelText("Recent denials")).toHaveTextContent(
      "1 recent event was denied or refused",
    );
    expect(bus.requests).toHaveLength(1);
  });

  it("shows recursion-cap hits and refused rewrites without returning output", async () => {
    installBus(
      surface({
        denials: 2,
        recent: [
          activity({ verdict: "recursion_blocked" }),
          activity({
            verdict: "rewrite_refused",
            kind: "rewrite_revalidation",
          }),
        ],
      }),
    );
    renderPanel();
    expect(
      await screen.findByText("Recursion cap reached"),
    ).toBeInTheDocument();
    expect(screen.getByText("Rewrite refused")).toBeInTheDocument();
  });

  it("rejects missing authority fields rather than inventing hook trust", async () => {
    installBus({
      ...surface({ registrations: [registration()] }),
      registrations: [{ ...registration(), trust: null }],
    });
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "unreadable snapshot",
    );
    expect(screen.queryByText("PreToolUse")).not.toBeInTheDocument();
  });

  it("says no hook objected when nothing decided an allow", async () => {
    installBus(
      surface({
        registrations: [registration()],
        recent: [
          activity({
            run_count: 1,
            runs: [{ trust: "global", outcome: "allow", decided: false }],
          }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByText("No hook objected.")).toBeInTheDocument();
    expect(screen.queryByLabelText("Deciding hook")).not.toBeInTheDocument();
  });
});
