import { renderHook, waitFor } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { store } from "../../app/store";
import { updateConfig } from "../../features/Config/configSlice";
import { change } from "../../features/Pages/pagesSlice";
import { sidebarSectionSnapshotReceived } from "../../features/Sidebar/sidebarSlice";
import { WorkspaceSurfaceRoutes } from "../../features/Workspace/WorkspaceSurfaceRoutes";
import { useContentRouting } from "../../hooks/useContentRouting";
import { buildApiUrl } from "../../services/refact/apiUrl";
import { stopEventBus } from "../../services/refact/eventBus/store";
import { renderApp } from "./RenderApp";

vi.mock("../../features/App", () => ({ App: () => null }));
vi.mock("react-dom/client", () => ({
  default: { createRoot: () => ({ render: vi.fn() }) },
}));

const webConfig = {
  host: "web",
  surface: "workspace",
  engineServed: true,
} as const;
const projectPath = "/p/project-a/";
const embeddedPath = `${projectPath}?refact_ide_bus=1`;
const start = (path: string) => {
  window.history.replaceState(null, "", path);
  renderApp(document.createElement("div"), webConfig);
};

describe("daemon project event-bus startup", () => {
  const fetch = vi.fn(() => new Promise<Response>(() => undefined));
  const post = vi.fn();
  const anyOpenId: unknown = expect.any(Number);

  beforeEach(() => {
    store.dispatch(updateConfig({ host: "web" }));
    fetch.mockClear();
    post.mockClear();
    vi.stubGlobal("fetch", fetch);
    vi.stubGlobal("refactIntellijEventBusV1", {
      send: post,
      subscribe: () => () => undefined,
    });
  });

  afterEach(() => {
    store.dispatch(stopEventBus());
    window.history.replaceState(null, "", "/");
    vi.unstubAllGlobals();
  });

  it("opens one direct SSE for standalone web", () => {
    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    start(projectPath);
    expect(fetch).toHaveBeenCalledExactlyOnceWith(
      "/v1/event-bus",
      expect.objectContaining({
        credentials: "same-origin",
        headers: { Accept: "text/event-stream" },
      }),
    );
    expect(post).not.toHaveBeenCalled();
    expect(store.getState().config.host).toBe("web");
  });

  it("opens no direct SSE before or after native bootstrap, even if the bridge installs late", () => {
    const query = vi.fn<NonNullable<Window["refactIntellijBusBootstrapV1"]>>();
    vi.stubGlobal("refactIntellijBusBootstrapV1", query);
    start(embeddedPath);
    expect(fetch).not.toHaveBeenCalled();
    expect(query).toHaveBeenCalledTimes(1);
    const request = query.mock.calls[0][0];
    expect(request.request).toBe("project");
    request.onSuccess("project-a");
    expect(fetch).not.toHaveBeenCalled();
    expect(post).not.toHaveBeenCalled();

    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    window.dispatchEvent(new Event("refact:intellij-bridge-ready"));
    window.dispatchEvent(new Event("refact:intellij-bridge-ready"));
    expect(post).toHaveBeenCalledExactlyOnceWith({
      type: "eventBus/ready",
      openId: anyOpenId,
    });
    expect(store.getState().config.host).toBe("web");
    expect(buildApiUrl(store.getState().config, "/v1/chat")).toBe("/v1/chat");
    store.dispatch(updateConfig({ host: "jetbrains" }));
    expect(post).toHaveBeenCalledTimes(1);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("uses a bridge that was already ready when native approval arrives", () => {
    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    const query = vi.fn<NonNullable<Window["refactIntellijBusBootstrapV1"]>>();
    vi.stubGlobal("refactIntellijBusBootstrapV1", query);
    start(embeddedPath);
    expect(post).not.toHaveBeenCalled();
    query.mock.calls[0][0].onSuccess("project-a");
    expect(post).toHaveBeenCalledExactlyOnceWith({
      type: "eventBus/ready",
      openId: anyOpenId,
    });
    expect(fetch).not.toHaveBeenCalled();
  });

  it("renegotiates the native relay after routing scrubs the query and the document reloads", async () => {
    const query = vi.fn<NonNullable<Window["refactIntellijBusBootstrapV1"]>>();
    vi.stubGlobal("refactIntellijBusBootstrapV1", query);
    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    start(`${embeddedPath}&token=fixture#/settings/privacy`);
    query.mock.calls[0][0].onSuccess("project-a");
    expect(post).toHaveBeenCalledExactlyOnceWith({
      type: "eventBus/ready",
      openId: anyOpenId,
    });

    store.dispatch(change({ name: "history" }));
    store.dispatch(
      sidebarSectionSnapshotReceived({ section: "workspace", status: "ready" }),
    );
    const routing = renderHook(() => useContentRouting(true, true), {
      wrapper: ({ children }) => (
        <Provider store={store}>
          <WorkspaceSurfaceRoutes>{children}</WorkspaceSurfaceRoutes>
        </Provider>
      ),
    });
    await waitFor(() => {
      expect(store.getState().pages.at(-1)?.name).toBe("privacy settings");
      expect(window.location.search).toBe("");
    });
    expect(window.location.hash).toBe("#/settings/privacy");
    routing.unmount();
    store.dispatch(stopEventBus());
    const reloadQuery =
      vi.fn<NonNullable<Window["refactIntellijBusBootstrapV1"]>>();
    vi.stubGlobal("refactIntellijBusBootstrapV1", reloadQuery);
    vi.stubGlobal("postIntellijMessage", undefined);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", undefined);
    post.mockClear();

    renderApp(document.createElement("div"), webConfig);
    expect(fetch).not.toHaveBeenCalled();
    expect(reloadQuery).toHaveBeenCalledTimes(1);
    reloadQuery.mock.calls[0][0].onSuccess("project-a");
    expect(post).not.toHaveBeenCalled();
    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    window.dispatchEvent(new Event("refact:intellij-bridge-ready"));
    expect(post).toHaveBeenCalledExactlyOnceWith({
      type: "eventBus/ready",
      openId: anyOpenId,
    });
    expect(fetch).not.toHaveBeenCalled();
    expect(window.location.search).toBe("");
  });

  it.each(["missing", "rejected", "stale"] as const)(
    "%s bootstrap does not activate the native bridge or fall back to HTTP",
    (scenario) => {
      vi.stubGlobal("postIntellijMessage", post);
      vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
      if (scenario !== "missing") {
        vi.stubGlobal(
          "refactIntellijBusBootstrapV1",
          (
            request: Parameters<
              NonNullable<Window["refactIntellijBusBootstrapV1"]>
            >[0],
          ) => {
            if (scenario === "stale") request.onSuccess("project-b");
            else request.onFailure();
          },
        );
      }
      start(embeddedPath);
      expect(post).not.toHaveBeenCalled();
      expect(fetch).not.toHaveBeenCalled();
      expect(store.getState().config.host).toBe("web");
    },
  );

  it("does not fall back to HTTP if the unmarked native document is refused", () => {
    const query = vi.fn<NonNullable<Window["refactIntellijBusBootstrapV1"]>>();
    vi.stubGlobal("refactIntellijBusBootstrapV1", query);
    vi.stubGlobal("postIntellijMessage", post);
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    start(projectPath);
    query.mock.calls[0][0].onFailure();
    expect(fetch).not.toHaveBeenCalled();
    expect(post).not.toHaveBeenCalled();
    expect(store.getState().config.host).toBe("web");
  });
});
