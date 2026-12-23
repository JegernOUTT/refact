import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { STUB_CAPS_RESPONSE } from "../__fixtures__/caps";
import { activeProvider } from "../__fixtures__/providers";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { readMetadataSection } from "../services/refact/clientState";
import {
  type TopicKey,
  topicKeyId,
} from "../services/refact/eventBus/protocol";
import { readCapsSnapshot } from "../services/refact/caps";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { setUpStore, type AppStore } from "../app/store";
import { InnerApp } from "./App";
import { updateConfig } from "./Config/configSlice";
import { setBackendStatus } from "./Connection";
import { push } from "./Pages/pagesSlice";
import { providersApi, selectProviderCatalog } from "../services/refact";
import { render, screen, waitFor } from "../utils/test-utils";
import { server } from "../utils/mockServer";

const act = rtlAct as typeof DomAct;

vi.mock("../components/Toolbar", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    Toolbar: () => React.createElement("nav", { "data-testid": "toolbar" }),
  };
});

vi.mock("../components/MCPInteractionCenter", () => ({
  MCPInteractionCenter: () => null,
}));

vi.mock("./DefaultModels", () => ({ DefaultModels: () => null }));

vi.mock("./Buddy/Companion/BuddyRailButton", () => ({
  BuddyRailButton: () => null,
}));

const sync = vi.hoisted(() => ({ issue: undefined as "load" | undefined }));
vi.mock("./Workspace/useSharedWorkspaces", async () => {
  const actual = await vi.importActual<
    typeof import("./Workspace/useSharedWorkspaces")
  >("./Workspace/useSharedWorkspaces");
  return {
    useSharedWorkspaces: (ready: boolean) => ({
      ...actual.useSharedWorkspaces(ready),
      issue: sync.issue,
    }),
  };
});

vi.mock("./Workspace/WorkspaceView", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    WorkspaceView: () =>
      React.createElement("section", { "data-testid": "workspace-view" }),
  };
});

vi.mock("./Dashboard", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    Dashboard: () =>
      React.createElement("section", { "data-testid": "dashboard" }),
  };
});

vi.mock("./Splash", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    SplashScreen: () =>
      React.createElement("section", { "data-testid": "splash-screen" }),
  };
});

vi.mock("./StatsDashboard", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    StatsDashboard: () => React.createElement("section"),
  };
});

vi.mock("./Tasks", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  const actual = await vi.importActual<typeof import("./Tasks")>("./Tasks");
  return {
    ...actual,
    TaskList: () => React.createElement("section"),
    TaskWorkspace: () => React.createElement("section"),
  };
});

vi.mock("./Knowledge", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    KnowledgeWorkspace: () => React.createElement("section"),
  };
});

vi.mock("./RefactDaemon", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    RefactDaemonPage: () => React.createElement("section"),
  };
});

vi.mock("./Buddy/BuddyHome", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    BuddyHome: () => React.createElement("section"),
  };
});

const CAPS_ERROR = "Model capabilities could not be loaded.";
const LOGIN_HEADING = "Unable to Load Providers";
const ACCESS_LOSS_GRACE_MS = 3_000;

const capsUnavailable = { status: "unavailable" };

const capsKey: TopicKey = {
  topic: "catalog.caps",
  scope: { kind: "project", project_id: "project-fixture" },
};
const openStores: AppStore[] = [];
function selectCaps(store: AppStore) {
  const frame = store.getState().eventBus.byKey[topicKeyId(capsKey)]?.frame;
  const caps = readCapsSnapshot(readMetadataSection(frame?.payload, "caps"));
  return caps ? { status: "ready", data: caps } : undefined;
}

function mockCaps(
  initial: unknown = STUB_CAPS_RESPONSE,
  provider = activeProvider,
) {
  const bus = catalogEventBus({
    "catalog.caps": { schema_version: 1, sections: { caps: initial } },
    "provider.catalog": { providers: [provider] },
    "provider.readiness": { providers: [activeProvider] },
  });
  return {
    ...bus,
    pushCaps: (value: unknown) =>
      bus.update("catalog.caps", { schema_version: 1, section: "caps", value }),
  };
}

function renderApp(store: AppStore) {
  const result = render(<InnerApp />, { store });
  openStores.push(store);
  act(() => {
    store.dispatch(startEventBus());
  });
  return result;
}

function createAppStore() {
  const store = setUpStore({
    config: {
      apiKey: "test",
      lspPort: 8001,
      themeProps: {},
      host: "web",
      lspUrl: "http://127.0.0.1:8001",
    },
    pages: [{ name: "history" }],
  });
  store.dispatch(
    updateConfig({ backendReady: true, connectionStatus: "ready" }),
  );
  store.dispatch(setBackendStatus({ status: "online" }));
  return store;
}

function queryBanner() {
  return document.querySelector('[data-element="caps-providers-error-banner"]');
}

function lastPageName(store: AppStore) {
  const pages = store.getState().pages;
  return pages[pages.length - 1]?.name;
}

async function waitForBootstrap(store: AppStore) {
  await waitFor(() => {
    const state = store.getState();
    expect(selectCaps(store)?.status).toBe("ready");
    expect(selectProviderCatalog(state)).toBeDefined();
  });
}

beforeEach(() => {
  vi.useRealTimers();
  sessionStorage.clear();
  localStorage.clear();
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  sync.issue = undefined;
  for (const store of openStores.splice(0)) store.dispatch(stopEventBus());
  vi.useRealTimers();
});

describe("App-level caps/providers error surface", () => {
  it.each(["model toggle", "provider update"] as const)(
    "keeps the selected provider mounted during caps refresh after a %s",
    async (action) => {
      let provider = { ...activeProvider, revision: 1 };
      const feed = mockCaps(STUB_CAPS_RESPONSE, provider);
      const legacyHits = vi.fn();
      const discoveryHits = vi.fn();
      let modelEnabled = false;
      const publishProviderChange = () => {
        provider = { ...provider, revision: provider.revision + 1 };
        feed.update("provider.catalog", { providers: [provider] }, "snapshot");
      };
      server.use(
        http.get("*/v1/providers", () =>
          HttpResponse.json({ providers: [activeProvider] }),
        ),
        http.get("*/v1/providers/openai", () =>
          HttpResponse.json({ ...provider, settings: {}, runtime: null }),
        ),
        http.get("*/v1/providers/openai/schema", () =>
          HttpResponse.json({ name: "openai", schema: "fields: {}" }),
        ),
        http.get("*/v1/providers/openai/quota", () =>
          HttpResponse.json({ detail: "Unavailable" }, { status: 503 }),
        ),
        http.get("*/v1/providers/openai/available-models", () => {
          discoveryHits(provider.revision);
          return HttpResponse.json({
            source: "model_caps",
            models: [
              {
                id: `navigation-model-${provider.revision}`,
                enabled: modelEnabled,
                n_ctx: 8192,
              },
            ],
          });
        }),
        http.post("*/v1/providers/openai/models/toggle", () => {
          modelEnabled = true;
          publishProviderChange();
          return HttpResponse.json({ success: true });
        }),
        http.post("*/v1/providers/openai", () => {
          publishProviderChange();
          return HttpResponse.json({ success: true });
        }),
        http.get("*/v1/caps", () => {
          legacyHits();
          return HttpResponse.json(STUB_CAPS_RESPONSE);
        }),
      );
      const store = createAppStore();
      const { user } = renderApp(store);
      await waitForBootstrap(store);
      act(() => {
        store.dispatch(push({ name: "providers page" }));
      });
      await user.click(
        await screen.findByRole("button", { name: /^OpenAI openai/ }),
      );
      await screen.findByText("navigation-model-1");
      expect(discoveryHits.mock.calls).toEqual([[1]]);
      const heading = screen.getByRole("heading", {
        name: "OpenAI Configuration",
      });

      if (action === "model toggle") {
        await user.click(screen.getByRole("switch"));
      } else {
        await act(async () => {
          await store
            .dispatch(
              providersApi.endpoints.updateProvider.initiate({
                providerName: "openai",
                settings: { display_name: "OpenAI" },
              }),
            )
            .unwrap();
        });
      }

      await screen.findByText("navigation-model-2");
      expect(discoveryHits.mock.calls).toEqual([[1], [2]]);
      expect(selectCaps(store)).toMatchObject({
        status: "ready",
        data: { chat_default_model: STUB_CAPS_RESPONSE.chat_default_model },
      });
      expect(heading).toBeInTheDocument();
      expect(
        screen.queryByRole("heading", { name: "Configured providers" }),
      ).not.toBeInTheDocument();

      act(() =>
        feed.pushCaps({
          ...STUB_CAPS_RESPONSE,
          chat_default_model: "refreshed-model",
        }),
      );
      await waitFor(() =>
        expect(selectCaps(store)).toMatchObject({
          status: "ready",
          data: { chat_default_model: "refreshed-model" },
        }),
      );
      expect(legacyHits).not.toHaveBeenCalled();
      expect(heading).toBeInTheDocument();
      expect(screen.getByRole("switch")).toHaveAttribute(
        "aria-checked",
        String(modelEnabled),
      );
    },
  );

  it("reports a failed workspace sync below the page, which stays in place", async () => {
    mockCaps();
    sync.issue = "load";
    const store = createAppStore();
    renderApp(store);
    const notice = await screen.findByText(/Changes aren’t syncing/);
    expect(
      screen.getByTestId("dashboard").compareDocumentPosition(notice),
    ).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
  });

  it("keeps the current page and shows the banner when caps fails after bootstrap", async () => {
    const feed = mockCaps();
    server.use(
      http.get("*/v1/providers", () =>
        HttpResponse.json({ providers: [activeProvider] }),
      ),
    );
    const store = createAppStore();

    renderApp(store);
    await waitForBootstrap(store);

    vi.useFakeTimers({ shouldAdvanceTime: true });
    act(() => feed.pushCaps(capsUnavailable));

    const alert = await screen.findByText(CAPS_ERROR);
    expect(alert.closest('[role="alert"]')).toBe(queryBanner());
    expect(queryBanner()?.querySelector("button")).toHaveTextContent("Retry");

    act(() => {
      vi.advanceTimersByTime(ACCESS_LOSS_GRACE_MS * 2);
    });

    expect(lastPageName(store)).toBe("history");
    expect(
      screen.queryByRole("heading", { name: LOGIN_HEADING }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("dashboard")).toBeInTheDocument();
    expect(queryBanner()).toHaveTextContent(CAPS_ERROR);
  });

  it("clears the banner after a successful retry and stays on the page", async () => {
    const feed = mockCaps();
    server.use(
      http.get("*/v1/providers", () =>
        HttpResponse.json({ providers: [activeProvider] }),
      ),
    );
    const store = createAppStore();

    const { user } = renderApp(store);
    await waitForBootstrap(store);

    act(() => feed.pushCaps(capsUnavailable));
    await screen.findByText(CAPS_ERROR);
    const retry = queryBanner()?.querySelector("button");
    if (!retry) throw new Error("Caps banner did not render its retry action");
    await user.click(retry);

    await waitFor(() => {
      expect(queryBanner()).not.toBeInTheDocument();
    });
    expect(lastPageName(store)).toBe("history");
    expect(screen.getByTestId("dashboard")).toBeInTheDocument();
    expect(
      feed.controls.some(
        (request) =>
          request.reset?.some(({ topic }) => topic === "catalog.caps"),
      ),
    ).toBe(true);
  });

  it("falls back to the login page when caps fails during boot", async () => {
    mockCaps(capsUnavailable);
    server.use(
      http.get("*/v1/providers", () =>
        HttpResponse.json({ providers: [activeProvider] }),
      ),
    );
    const store = createAppStore();

    renderApp(store);

    expect(
      await screen.findByRole("heading", { name: LOGIN_HEADING }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry" })).toBeEnabled();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(lastPageName(store)).toBe("login page");
  });

  it("still pops back to the login page when the session loses authorization", async () => {
    const bus = mockCaps();
    const store = createAppStore();

    renderApp(store);
    await waitForBootstrap(store);

    vi.useFakeTimers({ shouldAdvanceTime: true });
    await act(async () => {
      await Promise.resolve();
      bus.revoke();
    });
    await waitFor(() =>
      expect(store.getState().eventBus.error?.status).toBe(403),
    );

    act(() => {
      vi.advanceTimersByTime(ACCESS_LOSS_GRACE_MS);
    });

    expect(lastPageName(store)).toBe("login page");
  });
});
