import { afterEach, describe, expect, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { setUpStore, type AppStore } from "../app/store";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { LoginPage } from "../features/Login/LoginPage";
import { updateConfig } from "../features/Config/configSlice";
import { setBackendStatus } from "../features/Connection";
import { providersApi } from "../services/refact";
import { server } from "../utils/mockServer";
import { render, screen, waitFor } from "../utils/test-utils";

const act = rtlAct as typeof DomAct;
const ATTEMPT_ID = "00000000-0000-4000-8000-000000000017";

async function unmountLogin(view: Awaited<ReturnType<typeof startLogin>>) {
  view.unmount();
  await Promise.all(
    view.store.dispatch(providersApi.util.getRunningMutationsThunk()),
  );
}

const provider = {
  name: "claude_code",
  base_provider: "claude_code",
  display_name: "Claude Code",
  enabled: true,
  readonly: false,
  has_credentials: false,
  status: "configured",
  model_count: 0,
};
const schema = `
fields:
  backend:
    f_type: string
    f_default: bedrock
oauth:
  supported: true
`;

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
});

type SaveOrder = "catalog-first" | "response-first";

function mockSetup(order: SaveOrder = "catalog-first") {
  const settings = {
    backend: "bedrock",
    base_provider: provider.base_provider,
    display_name: provider.display_name,
  };
  let revision = 1;
  const detail = () => ({ ...provider, settings, revision, runtime: null });
  const bus = catalogEventBus({
    "provider.catalog": { providers: [{ ...provider, revision }] },
    "provider.readiness": { providers: [provider] },
    "provider.oauth": {
      providers: [
        {
          name: "claude_code",
          base_provider: "claude_code",
          configured: false,
        },
      ],
    },
  });
  let releaseResponse!: () => void;
  const responseGate = new Promise<void>((resolve) => {
    releaseResponse = resolve;
  });
  const pushCatalog = () =>
    bus.update("provider.catalog", {
      providers: [{ ...provider, revision }],
    });
  server.use(
    http.get("*/v1/providers/claude_code", () => HttpResponse.json(detail())),
    http.post("*/v1/providers/claude_code", async ({ request }) => {
      const update: unknown = await request.json();
      expect(update).toMatchObject({
        aws_profile: "work",
        aws_region: "eu-west-1",
      });
      Object.assign(settings, update);
      revision++;
      if (order === "catalog-first") {
        pushCatalog();
        await responseGate;
      }
      return HttpResponse.json({ success: true, provider: detail() });
    }),
    http.get("*/v1/providers/claude_code/bedrock/profiles", () =>
      HttpResponse.json({
        profiles: [{ name: "work", region: "eu-west-1", sso_configured: true }],
        suggested_profile: "work",
        suggested_region: "eu-west-1",
      }),
    ),
    http.get("*/v1/providers/claude_code/schema", () =>
      HttpResponse.json({ name: "claude_code", schema }),
    ),
    http.get("*/v1/providers/claude_code/available-models", () =>
      HttpResponse.json({ models: [], source: "model_caps" }),
    ),
    http.post("*/v1/providers/claude_code/oauth/start", () =>
      HttpResponse.json({
        session_id: "bedrock-1",
        attempt_id: ATTEMPT_ID,
        authorize_url: "",
        mode: "native",
        instructions: "Finish AWS sign-in on the engine host",
      }),
    ),
    http.post("*/v1/providers/claude_code/oauth/logout", () =>
      HttpResponse.json({ success: true }),
    ),
  );
  const updateUnrelatedRevision = () => {
    revision++;
    pushCatalog();
  };
  return { bus, order, pushCatalog, releaseResponse, updateUnrelatedRevision };
}

async function startLogin({
  bus,
  order,
  pushCatalog,
  releaseResponse,
}: ReturnType<typeof mockSetup>) {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      themeProps: {},
      host: "web",
      lspUrl: "http://127.0.0.1:8001",
    },
  });
  store.dispatch(
    updateConfig({ backendReady: true, connectionStatus: "ready" }),
  );
  store.dispatch(setBackendStatus({ status: "online" }));
  const view = render(<LoginPage />, { store });
  stores.push(store);
  act(() => {
    store.dispatch(startEventBus());
  });
  await view.user.click(
    await screen.findByRole("button", { name: /Claude Code/ }),
  );
  await view.user.click(await screen.findByText("Optional AWS SSO recovery"));
  await screen.findByDisplayValue("work");
  await view.user.click(
    screen.getByRole("button", {
      name: "Save selected profile for SSO recovery",
    }),
  );
  try {
    expect(await screen.findByText(/Provider settings changed/)).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Login" }),
    ).not.toBeInTheDocument();
    if (order === "response-first") {
      await act(async () => {
        await Promise.resolve();
        pushCatalog();
      });
    }
  } finally {
    releaseResponse();
  }
  await waitFor(() => {
    const data = providersApi.endpoints.getProvider.select({
      providerName: "claude_code",
    })(store.getState()).data;
    expect(data).toMatchObject({
      revision: 2,
      settings: { aws_profile: "work", aws_region: "eu-west-1" },
    });
    expect(
      screen.queryByText(/Provider settings changed/),
    ).not.toBeInTheDocument();
  });
  await view.user.click(await screen.findByRole("button", { name: "Login" }));
  await screen.findByText("Finish AWS sign-in on the engine host");
  await waitFor(() =>
    expect(bus.controls.at(-1)?.replace).toContainEqual({
      topic: "provider.oauth-attempt",
      scope: {
        kind: "project",
        project_id: "project-fixture",
        resource_id: ATTEMPT_ID,
      },
    }),
  );
  return { ...view, store };
}

describe("LoginPage Bedrock sign-in lifecycle", () => {
  test.each(["catalog-first", "response-first"] as const)(
    "keeps the selected provider through pushed pending updates without polling (save %s)",
    async (order) => {
      const setup = mockSetup(order);
      const { bus } = setup;
      const requests: unknown[] = [];
      server.use(
        http.post(
          "*/v1/providers/claude_code/oauth/exchange",
          async ({ request }) => {
            requests.push(await request.json());
            return HttpResponse.json({
              success: false,
              status: "pending",
              auth_status: "Waiting for AWS",
              output: `AWS device prompt ${requests.length}`,
            });
          },
        ),
      );
      const view = await startLogin(setup);
      const { store, user } = view;
      try {
        vi.useFakeTimers();
        await act(async () => {
          await Promise.resolve();
          bus.update("provider.oauth-attempt", { phase: "pending" });
          await vi.advanceTimersByTimeAsync(3_000);
        });
      } finally {
        vi.useRealTimers();
      }
      expect(requests).toEqual([]);
      expect(screen.queryByText(/AWS device prompt/)).not.toBeInTheDocument();
      expect(screen.getByRole("status")).toHaveTextContent(
        "Waiting for the sign-in command to finish",
      );
      await user.click(
        screen.getByRole("button", { name: "Load sign-in instructions" }),
      );
      await screen.findByText("AWS device prompt 1");
      await user.click(
        screen.getByRole("button", { name: "Refresh sign-in instructions" }),
      );
      await screen.findByText("AWS device prompt 2");
      expect(requests).toEqual([
        { session_id: "bedrock-1", code: "" },
        { session_id: "bedrock-1", code: "" },
      ]);
      expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();
      expect(
        screen.getByRole("button", { name: "Back to providers" }),
      ).toBeInTheDocument();
      expect(
        Object.values(store.getState().eventBus.byKey).some(
          (projection) =>
            projection?.frame?.topic === "catalog.caps" &&
            projection.frame.type === "snapshot",
        ),
      ).toBe(true);
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      await screen.findByRole("button", { name: "Login" });
      await act(async () => {
        await Promise.resolve();
        setup.updateUnrelatedRevision();
      });
      await user.click(
        await screen.findByRole("button", { name: "Reload provider" }),
      );
      await waitFor(() =>
        expect(
          screen.queryByRole("button", { name: "Reload provider" }),
        ).not.toBeInTheDocument(),
      );
      expect(
        screen.queryByRole("button", { name: "Login" }),
      ).not.toBeInTheDocument();
      expect(
        screen.getByRole("button", {
          name: "Save selected profile for SSO recovery",
        }),
      ).toBeEnabled();
      expect(bus.opens).toHaveLength(1);
      await unmountLogin(view);
    },
  );

  test.each([200, 400])(
    "retains explicit terminal Bedrock diagnostics for HTTP %s",
    async (status) => {
      const setup = mockSetup();
      const { bus } = setup;
      const exchange = vi.fn(() =>
        HttpResponse.json(
          status === 200
            ? {
                success: false,
                status: "failed",
                auth_status: "AWS SSO profile is missing",
                output: "Configure the AWS SSO profile first",
              }
            : { detail: "AWS SSO profile is missing" },
          { status },
        ),
      );
      server.use(
        http.post("*/v1/providers/claude_code/oauth/exchange", exchange),
      );
      const view = await startLogin(setup);
      await act(async () => {
        await Promise.resolve();
        bus.update("provider.oauth-attempt", { phase: "failed" });
      });
      await screen.findByRole("alert");
      expect(
        screen.queryByText("AWS SSO profile is missing"),
      ).not.toBeInTheDocument();
      expect(exchange).not.toHaveBeenCalled();
      await view.user.click(
        screen.getByRole("button", { name: "Load sign-in instructions" }),
      );
      expect(
        await screen.findByText("AWS SSO profile is missing"),
      ).toHaveAttribute("role", "alert");
      if (status === 200)
        expect(
          screen.getByText("Configure the AWS SSO profile first"),
        ).toBeInTheDocument();
      await waitFor(() =>
        expect(screen.getByRole("button", { name: "Try again" })).toBeEnabled(),
      );
      expect(screen.getByText("AWS SSO profile is missing")).toBeVisible();
      expect(
        screen.getByRole("button", { name: "Back to providers" }),
      ).toBeInTheDocument();
      expect(exchange).toHaveBeenCalledTimes(1);
      expect(bus.opens).toHaveLength(1);
      await unmountLogin(view);
    },
  );
});
