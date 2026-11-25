import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";

import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { updateConfig } from "../../features/Config/configSlice";
import { server } from "../../utils/mockServer";
import type { IndexingStatus } from "./clientState";
import { workingIndexingStatus } from "./clientStateFixture";
import { startEventBus, stopEventBus } from "./eventBus/store";
import { useIndexingStatus } from "./ragStatus";

const projectEngine = "https://engine.example/p/project-fixture";
const stores: AppStore[] = [];

function Status({ label, project }: { label: string; project?: string }) {
  const feed = useIndexingStatus(project);
  return (
    <output aria-label={label}>
      {feed.status === "ready" ? feed.data.state : feed.status}
    </output>
  );
}

function setup(config = {}) {
  const store = setUpStore({
    config: {
      apiKey: "token",
      lspPort: 0,
      themeProps: {},
      host: "web",
      lspUrl: projectEngine,
      ...config,
    },
  });
  stores.push(store);
  return store;
}

function startBus(store: AppStore) {
  act(() => {
    store.dispatch(startEventBus());
  });
}

function recordRequests() {
  const requests: {
    method: string;
    path: string;
    auth: string | null;
    credentials: RequestCredentials;
    signal: AbortSignal;
  }[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push({
      method: request.method,
      path: new URL(request.url).pathname,
      auth: request.headers.get("authorization"),
      credentials: request.credentials,
      signal: request.signal,
    });
  });
  return requests;
}

function holdOpens() {
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.get("*/v1/event-bus", async () => {
      await gate;
    }),
  );
  return release;
}

function useFakeClock() {
  vi.useFakeTimers({
    toFake: [
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
      "Date",
    ],
  });
}

async function advanceUntil(done: () => boolean, leadMs: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(leadMs);
  });
  for (let waited = 0; !done() && waited < 5_000; waited += 100) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
  }
}

const indexing = (value: IndexingStatus | null) => ({
  schema_version: 1,
  sections: { indexing: value },
});
const indexingChange = (value: IndexingStatus | null) => ({
  schema_version: 1,
  section: "indexing",
  value,
});
const stateOf = (label: string) => screen.getByLabelText(label).textContent;

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  Reflect.deleteProperty(document, "visibilityState");
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("indexing status over the event bus", () => {
  it("shares one route-prefixed connection across consumers, ignores visibility and aborts only when the bus stops", async () => {
    const bus = catalogEventBus({
      "workspace.indexing": indexing(workingIndexingStatus),
    });
    const requests = recordRequests();
    const show = (state: DocumentVisibilityState) => {
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value: state,
      });
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
    };
    show("visible");
    const store = setup();
    const view = render(
      <Provider store={store}>
        <Status label="toolbar" />
        <Status label="overview" project="project-fixture" />
      </Provider>,
    );
    startBus(store);
    await waitFor(() => expect(stateOf("overview")).toBe("working"));
    expect(stateOf("toolbar")).toBe("working");
    expect(bus.opens).toEqual([`${projectEngine}/v1/event-bus`]);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace).toEqual([
      {
        topic: "workspace.indexing",
        scope: { kind: "project", project_id: "project-fixture" },
      },
    ]);
    const [opened] = requests;
    expect(opened.auth).toBe("Bearer token");
    expect(opened.credentials).toBe("same-origin");

    view.rerender(
      <Provider store={store}>
        <Status label="toolbar" />
      </Provider>,
    );
    show("hidden");
    expect(stateOf("toolbar")).toBe("working");
    show("visible");
    expect(stateOf("toolbar")).toBe("working");
    expect(opened.signal.aborted).toBe(false);
    expect(bus.controls).toHaveLength(1);

    view.unmount();
    await waitFor(() => expect(bus.controls).toHaveLength(2));
    expect(bus.controls[1].replace).toEqual([]);
    expect(opened.signal.aborted).toBe(false);
    expect(bus.opens).toHaveLength(1);

    act(() => {
      store.dispatch(stopEventBus());
    });
    await waitFor(() => expect(opened.signal.aborted).toBe(true));
  });

  it("replaces the connection on credential and project changes without displaying stale state", async () => {
    catalogEventBus({ "workspace.indexing": indexing(workingIndexingStatus) });
    const requests = recordRequests();
    const store = setup({ apiKey: "first-token" });
    render(
      <Provider store={store}>
        <Status label="toolbar" />
      </Provider>,
    );
    startBus(store);
    await waitFor(() => expect(stateOf("toolbar")).toBe("working"));
    expect(requests[0].auth).toBe("Bearer first-token");
    expect(JSON.stringify(store.getState().eventBus)).not.toContain(
      "first-token",
    );
    expect(JSON.stringify(store.getState().eventBus)).not.toContain(
      "first-token",
    );

    catalogEventBus({
      "workspace.indexing": indexing({
        ...workingIndexingStatus,
        state: "indexing",
      }),
    });
    act(() => {
      store.dispatch(updateConfig({ apiKey: "second-token" }));
    });
    expect(stateOf("toolbar")).toBe("connecting");
    await waitFor(() => expect(stateOf("toolbar")).toBe("indexing"));
    const secondOpen = requests.filter(({ method }) => method === "GET")[1];
    expect(secondOpen.auth).toBe("Bearer second-token");
    await waitFor(() => expect(requests[0].signal.aborted).toBe(true));

    catalogEventBus({ "workspace.indexing": indexing(null) });
    act(() => {
      store.dispatch(updateConfig({ lspUrl: "https://engine.example/other" }));
    });
    expect(stateOf("toolbar")).toBe("connecting");
    await waitFor(() => expect(stateOf("toolbar")).toBe("unavailable"));
    const thirdOpen = requests.filter(({ method }) => method === "GET")[2];
    expect(thirdOpen.path).toBe("/other/v1/event-bus");
    expect(thirdOpen.auth).toBe("Bearer second-token");
    await waitFor(() => expect(secondOpen.signal.aborted).toBe(true));
    expect(JSON.stringify(store.getState().eventBus)).not.toContain(
      "first-token",
    );
  });

  it("retains last status when the stream goes silent and bootstraps from a restarted worker's fresh snapshot, not a legacy GET", async () => {
    useFakeClock();
    const first = catalogEventBus({
      "workspace.indexing": indexing(workingIndexingStatus),
    });
    const requests = recordRequests();
    const store = setup({ lspUrl: "https://engine.example" });
    render(
      <Provider store={store}>
        <Status label="toolbar" />
      </Provider>,
    );
    startBus(store);
    await vi.waitFor(() => expect(stateOf("toolbar")).toBe("working"));

    catalogEventBus(
      {
        "workspace.indexing": indexing({
          ...workingIndexingStatus,
          state: "indexing",
        }),
      },
      { epoch: "restarted" },
    );
    const release = holdOpens();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
    });
    expect(stateOf("toolbar")).toBe("working");
    expect(first.opens).toHaveLength(1);
    expect(first.controls).toHaveLength(1);

    await advanceUntil(
      () => store.getState().eventBus.status === "reconnecting",
      31_000,
    );
    expect(store.getState().eventBus.status).toBe("reconnecting");
    expect(stateOf("toolbar")).toBe("working");

    release();
    await vi.waitFor(() => expect(stateOf("toolbar")).toBe("indexing"));
    expect(requests.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
    ]);
  });

  it("resumes pushed updates after the stream goes silent and reconnects to the same worker", async () => {
    useFakeClock();
    const bus = catalogEventBus({
      "workspace.indexing": indexing(workingIndexingStatus),
    });
    const requests = recordRequests();
    const store = setup({ lspUrl: "https://engine.example" });
    render(
      <Provider store={store}>
        <Status label="toolbar" />
      </Provider>,
    );
    startBus(store);
    await vi.waitFor(() => expect(stateOf("toolbar")).toBe("working"));

    const release = holdOpens();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
    });
    expect(stateOf("toolbar")).toBe("working");
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);

    await advanceUntil(
      () => store.getState().eventBus.status === "reconnecting",
      31_000,
    );
    expect(store.getState().eventBus.status).toBe("reconnecting");
    expect(stateOf("toolbar")).toBe("working");

    release();
    await vi.waitFor(() => expect(bus.controls).toHaveLength(2));
    act(() => {
      bus.update(
        "workspace.indexing",
        indexingChange({ ...workingIndexingStatus, state: "indexing" }),
      );
    });
    await vi.waitFor(() => expect(stateOf("toolbar")).toBe("indexing"));
    expect(requests.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
    ]);
  });

  it("does not poll or fall back when the engine does not serve the bus", async () => {
    server.use(
      http.get("*/v1/event-bus", () => new HttpResponse(null, { status: 404 })),
    );
    const requests = recordRequests();
    const store = setup({ lspUrl: "https://engine.example" });
    render(
      <Provider store={store}>
        <Status label="toolbar" />
      </Provider>,
    );
    startBus(store);
    await waitFor(() =>
      expect(store.getState().eventBus.status).toBe("failed"),
    );

    useFakeClock();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(stateOf("toolbar")).toBe("connecting");
    expect(store.getState().eventBus.status).toBe("failed");
    expect(requests.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "GET /v1/event-bus",
    ]);
  });
});
