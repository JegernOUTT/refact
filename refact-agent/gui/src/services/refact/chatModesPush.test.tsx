import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { http } from "msw";
import { act } from "react-dom/test-utils";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";

import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import { useGetChatModesQuery, type ChatModeInfo } from "./chatModes";
import type { IndexingStatus } from "./clientState";
import { workingIndexingStatus } from "./clientStateFixture";
import { startEventBus, stopEventBus } from "./eventBus/store";
import { useIndexingStatus } from "./ragStatus";

const engineUrl = "https://engine.example/p/project-fixture";
const agent: ChatModeInfo = {
  id: "agent",
  title: "Agent",
  description: "Make changes",
  tools_count: 12,
  thread_defaults: {
    include_project_info: true,
    auto_approve_editing_tools: true,
    auto_approve_dangerous_commands: false,
  },
  ui: { order: -10, tags: ["editing", "tools"] },
};
const stores: AppStore[] = [];

function ModeList({ label }: { label: string }) {
  const { data, isLoading, status } = useGetChatModesQuery(undefined);
  return (
    <output aria-label={label}>
      {isLoading ? "loading" : data ? JSON.stringify(data.modes) : status}
    </output>
  );
}

function Indexing() {
  const feed = useIndexingStatus();
  return (
    <output aria-label="indexing">
      {feed.status === "ready" ? feed.data.state : feed.status}
    </output>
  );
}

function setup() {
  const store = setUpStore({
    config: {
      apiKey: "token",
      lspPort: 0,
      themeProps: {},
      host: "web",
      lspUrl: engineUrl,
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
    signal: AbortSignal;
  }[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push({
      method: request.method,
      path: new URL(request.url).pathname,
      auth: request.headers.get("authorization"),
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

const modesSnapshot = (modes: unknown) => ({
  schema_version: 1,
  sections: { modes },
});
const modesChange = (value: unknown) => ({
  schema_version: 1,
  section: "modes",
  value,
});
const indexingSnapshot = (indexing: IndexingStatus | null) => ({
  schema_version: 1,
  sections: { indexing },
});
const indexingChange = (value: IndexingStatus | null) => ({
  schema_version: 1,
  section: "indexing",
  value,
});

const valueFor = (label: string) => screen.getByLabelText(label).textContent;

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.useRealTimers();
});

describe("pushed chat modes", () => {
  it("shares one bus connection between mode readers and indexing and updates a mounted view in place", async () => {
    const bus = catalogEventBus({
      "catalog.modes": modesSnapshot(null),
      "workspace.indexing": indexingSnapshot(workingIndexingStatus),
    });
    const requests = recordRequests();
    const store = setup();
    const view = render(
      <Provider store={store}>
        <ModeList label="composer" />
        <ModeList label="task" />
        <Indexing />
      </Provider>,
    );
    expect(valueFor("composer")).toBe("loading");

    startBus(store);
    await waitFor(() => expect(valueFor("composer")).toBe("unavailable"));
    expect(valueFor("indexing")).toBe("working");
    expect(bus.opens).toEqual([`${engineUrl}/v1/event-bus`]);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace?.map(({ topic }) => topic).sort()).toEqual([
      "catalog.modes",
      "workspace.indexing",
    ]);
    const [opened] = requests;
    expect(opened.auth).toBe("Bearer token");

    await act(async () => {
      bus.update("catalog.modes", modesChange({ modes: [agent] }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe(JSON.stringify([agent]));
    expect(valueFor("task")).toBe(JSON.stringify([agent]));

    await act(async () => {
      bus.update(
        "catalog.modes",
        modesChange({ modes: [agent, { ...agent, ui: null }] }),
      );
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe("unavailable");
    expect(valueFor("indexing")).toBe("working");
    await act(async () => {
      bus.update("catalog.modes", modesChange({ modes: [] }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe("[]");
    await act(async () => {
      bus.update("workspace.indexing", indexingChange(null));
      await Promise.resolve();
    });
    expect(valueFor("indexing")).toBe("unavailable");
    expect(valueFor("composer")).toBe("[]");
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);

    view.rerender(
      <Provider store={store}>
        <ModeList label="composer" />
      </Provider>,
    );
    await waitFor(() => expect(bus.controls).toHaveLength(2));
    expect(bus.controls[1].replace?.map(({ topic }) => topic)).toEqual([
      "catalog.modes",
    ]);
    await act(async () => {
      bus.update("catalog.modes", modesChange({ modes: [agent] }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe(JSON.stringify([agent]));
    expect(opened.signal.aborted).toBe(false);

    view.unmount();
    expect(opened.signal.aborted).toBe(false);
    act(() => {
      store.dispatch(stopEventBus());
    });
    await waitFor(() => expect(opened.signal.aborted).toBe(true));
    expect(bus.opens).toHaveLength(1);
  });

  it("clears modes on workspace reset and only accepts a restarted worker's fresh snapshot after reconnect", async () => {
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
    const first = catalogEventBus({
      "catalog.modes": modesSnapshot({ modes: [agent] }),
    });
    const requests = recordRequests();
    const store = setup();
    render(
      <Provider store={store}>
        <ModeList label="composer" />
      </Provider>,
    );
    startBus(store);
    await vi.waitFor(() =>
      expect(valueFor("composer")).toBe(JSON.stringify([agent])),
    );

    await act(async () => {
      first.update("catalog.modes", modesSnapshot(null), "snapshot");
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe("unavailable");
    await act(async () => {
      first.update("catalog.modes", modesChange({ modes: [agent] }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe(JSON.stringify([agent]));

    const renamed = [{ ...agent, title: "Project Agent", tools_count: 0 }];
    catalogEventBus(
      { "catalog.modes": modesSnapshot({ modes: renamed }) },
      { epoch: "restarted" },
    );
    const release = holdOpens();
    await advanceUntil(
      () => store.getState().eventBus.status === "reconnecting",
      44_000,
    );
    expect(store.getState().eventBus.status).toBe("reconnecting");
    expect(valueFor("composer")).toBe(JSON.stringify([agent]));

    release();
    await vi.waitFor(() =>
      expect(valueFor("composer")).toBe(JSON.stringify(renamed)),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
    });
    expect(valueFor("composer")).toBe(JSON.stringify(renamed));
    expect(requests.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "GET /p/project-fixture/v1/event-bus",
      "POST /p/project-fixture/v1/event-bus/control",
      "GET /p/project-fixture/v1/event-bus",
      "POST /p/project-fixture/v1/event-bus/control",
    ]);
  });

  it("clears modes on workspace reset and does not rewind to a replayed snapshot after the stream reconnects", async () => {
    vi.useFakeTimers({
      toFake: [
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "clearInterval",
        "Date",
      ],
    });
    const bus = catalogEventBus({
      "catalog.modes": modesSnapshot({ modes: [agent] }),
    });
    const requests = recordRequests();
    const store = setup();
    render(
      <Provider store={store}>
        <ModeList label="composer" />
      </Provider>,
    );
    startBus(store);
    await vi.waitFor(() =>
      expect(valueFor("composer")).toBe(JSON.stringify([agent])),
    );

    await act(async () => {
      bus.update("catalog.modes", modesSnapshot(null), "snapshot");
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe("unavailable");
    await act(async () => {
      bus.update("catalog.modes", modesChange({ modes: [agent] }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe(JSON.stringify([agent]));
    const renamed = [{ ...agent, title: "Project Agent", tools_count: 0 }];
    await act(async () => {
      bus.update("catalog.modes", modesChange({ modes: renamed }));
      await Promise.resolve();
    });
    expect(valueFor("composer")).toBe(JSON.stringify(renamed));

    const release = holdOpens();
    await advanceUntil(
      () => store.getState().eventBus.status === "reconnecting",
      44_000,
    );
    expect(store.getState().eventBus.status).toBe("reconnecting");
    expect(valueFor("composer")).toBe(JSON.stringify(renamed));

    release();
    await vi.waitFor(() =>
      expect(store.getState().eventBus.status).toBe("connected"),
    );
    expect(bus.controls).toHaveLength(2);
    expect(valueFor("composer")).toBe(JSON.stringify(renamed));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
    });
    expect(valueFor("composer")).toBe(JSON.stringify(renamed));
    expect(requests.map(({ method, path }) => `${method} ${path}`)).toEqual([
      "GET /p/project-fixture/v1/event-bus",
      "POST /p/project-fixture/v1/event-bus/control",
      "GET /p/project-fixture/v1/event-bus",
      "POST /p/project-fixture/v1/event-bus/control",
    ]);
  });
});
