import { addListener, type UnknownAction } from "@reduxjs/toolkit";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { beforeEach, describe, expect, it } from "vitest";
import { browserEventBus } from "../../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../../app/store";
import { browserShellApi } from "../../../services/refact/browserShellApi";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import { render, waitFor } from "../../../utils/test-utils";
import { setApiKey, updateConfig } from "../../Config/configSlice";
import {
  browserStatusInterest,
  selectBrowserAgentRecentlyActive,
  selectProjectBrowserStatus,
} from "../browserViews";
import { useProjectBrowserStatus } from "../useProjectBrowserStatus";
import {
  selectShellDownloads,
  selectShellHealth,
  selectShellPending,
  selectShellResume,
  selectShellTab,
  selectShellTabs,
} from "./browserShellSlice";
import {
  applyShellFixture,
  fakeShellEventStream,
  shellDownload,
  shellHistory,
  shellTab,
} from "./testUtils";
import { useBrowserShellEvents } from "./useBrowserShellEvents";

const probeApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    scopeProbe: build.query<unknown, string>({
      query: (path) => ({ path }),
    }),
  }),
});

const dialog = {
  dialog_id: "dialog-1",
  kind: "alert" as const,
  message: "Hello",
  default_prompt: "",
  frame_origin: "https://example.test",
  during_agent: false,
  opened_ms: 1,
};

beforeEach(() => {
  server.use(
    http.post("*/v1/browser/project/probe", () =>
      HttpResponse.json({ cached: true }),
    ),
  );
});

function engineStore(lspUrl = "http://engine-a.test", apiKey = "key-a") {
  const store = setUpStore();
  store.dispatch(updateConfig({ lspUrl, apiKey }));
  return store;
}

function Subscriber() {
  useBrowserShellEvents();
  return null;
}

function seed(store: AppStore) {
  const h = shellHistory();
  applyShellFixture(
    store,
    h.snapshot([shellTab("t1", { dialog })], [shellDownload("d1")]),
  );
  return h;
}

async function cacheProbe(store: AppStore) {
  await store.dispatch(probeApi.endpoints.scopeProbe.initiate("probe"));
  expect(
    probeApi.endpoints.scopeProbe.select("probe")(store.getState()).data,
  ).toEqual({ cached: true });
}

function expectNoScopedState(store: AppStore) {
  const state = store.getState();
  expect(selectShellTabs(state, "runtime-a")).toEqual([]);
  expect(selectShellPending(state, "runtime-a", "t1").dialog).toBeNull();
  expect(selectShellDownloads(state, "runtime-a")).toEqual([]);
  expect(selectShellResume(state)).toBeUndefined();
  expect(selectShellHealth(state)).toBe("down");
  expect(
    probeApi.endpoints.scopeProbe.select("probe")(state).isUninitialized,
  ).toBe(true);
}

describe("browser shell engine scope", () => {
  it("drops shell state, the resume point and the shell API cache when the engine endpoint changes with nothing mounted", async () => {
    const store = engineStore();
    seed(store);
    await cacheProbe(store);
    expect(selectShellResume(store.getState())).toEqual({
      runtime_id: "runtime-a",
      epoch: 1,
      seq: 0,
    });
    store.dispatch(updateConfig({ lspUrl: "http://engine-b.test" }));
    expectNoScopedState(store);
  });

  it("drops shell state, the resume point and the shell API cache when the API key changes with nothing mounted", async () => {
    const store = engineStore();
    seed(store);
    await cacheProbe(store);
    store.dispatch(setApiKey("key-b"));
    expectNoScopedState(store);
  });

  it("keeps the state and resumes after a remount when the engine scope stays the same", async () => {
    const events = fakeShellEventStream();
    const store = engineStore();
    const first = render(<Subscriber />, { store });
    await waitFor(() => expect(events.requests).toHaveLength(1));
    const h = shellHistory();
    events.send(
      h.snapshot([shellTab("t1")]),
      h.next({ type: "tab_updated", tab_id: "t1", patch: { title: "Live" } }),
    );
    await waitFor(() =>
      expect(selectShellTab(store.getState(), "runtime-a", "t1")?.title).toBe(
        "Live",
      ),
    );
    first.unmount();
    expect(events.requests[0].signal.aborted).toBe(true);
    store.dispatch(updateConfig({ themeProps: { appearance: "light" } }));
    expect(selectShellTab(store.getState(), "runtime-a", "t1")?.title).toBe(
      "Live",
    );
    render(<Subscriber />, { store });
    await waitFor(() => expect(events.requests).toHaveLength(2));
    expect(events.requests[1].body).toEqual({
      resume: { runtime_id: "runtime-a", epoch: 1, seq: 1 },
    });
  });

  it("opens the new endpoint without the old resume point and ignores what the old stream still delivers", async () => {
    const events = fakeShellEventStream();
    const store = engineStore();
    render(<Subscriber />, { store });
    await waitFor(() => expect(events.requests).toHaveLength(1));
    expect(new URL(events.requests[0].url).host).toBe("engine-a.test");
    const h = shellHistory();
    events.send(h.snapshot([shellTab("t1")]));
    await waitFor(() =>
      expect(selectShellTab(store.getState(), "runtime-a", "t1")).toBeDefined(),
    );
    act(() => {
      store.dispatch(updateConfig({ lspUrl: "http://engine-b.test" }));
    });
    expect(selectShellTabs(store.getState(), "runtime-a")).toEqual([]);
    await waitFor(() => expect(events.requests).toHaveLength(2));
    expect(events.requests[0].signal.aborted).toBe(true);
    expect(new URL(events.requests[1].url).host).toBe("engine-b.test");
    expect(events.requests[1].body).toEqual({});
    expect(selectShellTabs(store.getState(), "runtime-a")).toEqual([]);
    events.send(shellHistory("runtime-b").snapshot([shellTab("t9")]));
    await waitFor(() =>
      expect(selectShellTab(store.getState(), "runtime-b", "t9")).toBeDefined(),
    );
    expect(selectShellTab(store.getState(), "runtime-a", "t1")).toBeUndefined();
  });

  it("does not retry a refused subscription until the engine scope changes", async () => {
    const requests: string[] = [];
    server.use(
      http.post("*/v1/browser/project/events/subscribe", ({ request }) => {
        requests.push(request.url);
        return HttpResponse.json(
          { detail: "Not allowed", code: "untrusted_caller" },
          { status: 403 },
        );
      }),
    );
    const store = engineStore();
    const first = render(<Subscriber />, { store });
    await waitFor(() => expect(requests).toHaveLength(1));
    await waitFor(() =>
      expect(selectShellHealth(store.getState())).toBe("down"),
    );
    await act(() => new Promise((resolve) => setTimeout(resolve, 600)));
    expect(requests).toHaveLength(1);
    first.unmount();
    const second = render(<Subscriber />, { store });
    await act(() => new Promise((resolve) => setTimeout(resolve, 300)));
    expect(requests).toHaveLength(1);
    act(() => {
      store.dispatch(setApiKey("key-b"));
    });
    await waitFor(() => expect(requests).toHaveLength(2));
    second.unmount();
  });

  it("reopens after a batched A -> B -> A credential round trip and keeps the key out of shell actions and state", async () => {
    const events = fakeShellEventStream();
    const store = engineStore("http://engine-a.test", "secret-key-A");
    const actions: UnknownAction[] = [];
    store.dispatch(
      addListener({
        predicate: () => true,
        effect: (action) => {
          actions.push(action);
        },
      }),
    );
    render(<Subscriber />, { store });
    await waitFor(() => expect(events.requests).toHaveLength(1));
    const before = shellHistory("runtime-a", 1);
    events.send(before.snapshot([shellTab("t1", { title: "Before" })]));
    await waitFor(() =>
      expect(selectShellTab(store.getState(), "runtime-a", "t1")?.title).toBe(
        "Before",
      ),
    );

    act(() => {
      store.dispatch(setApiKey("secret-key-B"));
      store.dispatch(setApiKey("secret-key-A"));
    });
    await waitFor(() => expect(events.requests).toHaveLength(2));
    expect(events.requests[0].signal.aborted).toBe(true);
    expect(events.requests[1].body).toEqual({});
    expect(selectShellTabs(store.getState(), "runtime-a")).toEqual([]);

    const after = shellHistory("runtime-a", 2);
    events.send(
      after.snapshot([shellTab("t1", { title: "Fresh" })]),
      after.next({
        type: "tab_updated",
        tab_id: "t1",
        patch: { title: "After" },
      }),
    );
    await waitFor(() =>
      expect(selectShellTab(store.getState(), "runtime-a", "t1")?.title).toBe(
        "After",
      ),
    );
    expect(selectShellHealth(store.getState())).toBe("live");

    const shellActions = actions.filter((action) =>
      action.type.startsWith("browserShell"),
    );
    expect(shellActions.length).toBeGreaterThan(0);
    for (const secret of ["secret-key-A", "secret-key-B"]) {
      expect(JSON.stringify(shellActions)).not.toContain(secret);
      expect(JSON.stringify(store.getState().browserShell)).not.toContain(
        secret,
      );
      expect(
        JSON.stringify(store.getState()[browserShellApi.reducerPath]),
      ).not.toContain(secret);
    }
  });
  it("forgets engine A's status, its stable copy and agent history on a switch, then shows only engine B's status", async () => {
    const engineStatus = (
      runtimeId: string | null,
      tabIds: string[],
      busy = false,
    ) => ({
      project_id: "test-project",
      running: true,
      connected: true,
      busy,
      runtime_id: runtimeId,
      active_tab: tabIds[0] ?? null,
      tabs: tabIds.map((tabId) => ({
        tab_id: tabId,
        url: `https://example.test/${tabId}`,
        title: tabId,
        active: false,
        name: null,
        opened_by_chat: null,
        last_chat: null,
        last_used_ms: null,
      })),
    });
    const bus = browserEventBus(engineStatus("runtime-a", ["a1", "a2"]));
    const store = setUpStore();
    store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
    bus.start(store);
    store.dispatch(
      updateConfig({ lspUrl: "http://engine-a.test", apiKey: "key-a" }),
    );
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.runtime_id).toBe(
        "runtime-a",
      ),
    );
    expect(new URL(bus.opens[bus.opens.length - 1]).host).toBe("engine-a.test");
    const h = shellHistory();
    applyShellFixture(
      store,
      h.snapshot([shellTab("a1")]),
      h.next({
        type: "agent_activity",
        tab_id: "a1",
        chat_id: "chat-1",
        root_chat_id: null,
        batch_id: "batch-1",
        phase: "end",
        ok: true,
      }),
    );
    expect(
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        "a1",
        Date.now(),
      ),
    ).toBe(true);
    const shown: (string | null | undefined)[] = [];
    let switched = false;
    store.subscribe(() => {
      if (!switched) return;
      const status = selectProjectBrowserStatus(store.getState());
      shown.push(status?.runtime_id);
      for (const tab of status?.tabs ?? []) shown.push(tab.tab_id);
    });

    act(() => {
      switched = true;
      store.dispatch(updateConfig({ lspUrl: "http://engine-b.test" }));
    });
    expect(selectProjectBrowserStatus(store.getState())).toBeUndefined();
    bus.status(engineStatus(null, [], true));
    expect(
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        "a1",
        Date.now(),
      ),
    ).toBe(false);

    function StatusReader() {
      useProjectBrowserStatus();
      return null;
    }
    const view = render(<StatusReader />, { store });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    expect(selectProjectBrowserStatus(store.getState())?.tabs).toEqual([]);
    expect(new URL(bus.opens[bus.opens.length - 1]).host).toBe("engine-b.test");
    act(() => bus.status(engineStatus("runtime-b", ["b1"])));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.runtime_id).toBe(
        "runtime-b",
      ),
    );
    expect(
      shown.filter((id) => id === "runtime-a" || id === "a1" || id === "a2"),
    ).toEqual([]);
    view.unmount();
  });
});
