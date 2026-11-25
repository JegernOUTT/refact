import { describe, expect, it } from "vitest";
import { setUpStore } from "../../../app/store";
import { setApiKey, updateConfig } from "../../Config/configSlice";
import { selectBrowserAgentRecentlyActive } from "../browserViews";
import {
  applyShellEvents,
  findResultReceived,
  followAgentCleared,
  followAgentPaused,
  followAgentSet,
  selectAgentActivity,
  selectFollowAgent,
  selectShellDownloads,
  selectShellFind,
  selectShellHealth,
  selectShellHealthSince,
  selectShellPending,
  selectShellResume,
  selectShellResyncRequested,
  selectShellGeneration,
  selectShellRuntimeId,
  selectShellTab,
  selectShellTabs,
  shellChannelClosed,
  shellChannelConnecting,
  shellChannelOpened,
  shellChannelStopped,
} from "./browserShellSlice";
import { shellDownload, shellHistory, shellTab } from "./testUtils";

const dialog = {
  dialog_id: "dialog-1",
  kind: "confirm" as const,
  message: "Leave?",
  default_prompt: "",
  frame_origin: "https://example.test",
  during_agent: false,
  opened_ms: 5,
};

function liveStore() {
  const store = setUpStore();
  store.dispatch(shellChannelConnecting());
  store.dispatch(shellChannelOpened());
  return store;
}

describe("browserShellSlice events", () => {
  it("replaces the runtime's state with each snapshot and keys it by runtime", () => {
    const store = liveStore();
    const a = shellHistory("runtime-a");
    store.dispatch(
      applyShellEvents([
        a.snapshot([shellTab("t1"), shellTab("t2")], [shellDownload("d1")]),
        a.next({ type: "tab_updated", tab_id: "t1", patch: { title: "One" } }),
      ]),
    );
    let state = store.getState();
    expect(selectShellTabs(state, "runtime-a").map((tab) => tab.title)).toEqual(
      ["One", "Page t2"],
    );
    expect(selectShellTab(state, "runtime-b", "t1")).toBeUndefined();
    expect(selectShellTabs(state, null)).toEqual([]);

    store.dispatch(
      applyShellEvents([
        a.at(9, { type: "snapshot", tabs: [shellTab("t3")], downloads: [] }),
      ]),
    );
    state = store.getState();
    expect(
      selectShellTabs(state, "runtime-a").map((tab) => tab.tab_id),
    ).toEqual(["t3"]);
    expect(selectShellDownloads(state, "runtime-a")).toEqual([]);
    expect(selectShellResume(state)).toEqual({
      runtime_id: "runtime-a",
      epoch: 1,
      seq: 9,
    });

    const b = shellHistory("runtime-b", 4);
    store.dispatch(applyShellEvents([b.snapshot([shellTab("t9")])]));
    state = store.getState();
    expect(selectShellRuntimeId(state)).toBe("runtime-b");
    expect(selectShellTab(state, "runtime-a", "t3")).toBeUndefined();
    expect(selectShellTab(state, "runtime-b", "t9")?.title).toBe("Page t9");
  });

  it("applies contiguous tab events, replaces nested patch values and forgets closed tabs", () => {
    const store = liveStore();
    const h = shellHistory();
    const agent = {
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: "batch-1",
      since_ms: 10,
      step: null,
    };
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1")]),
        h.next({
          type: "tab_created",
          tab: shellTab("t2", { opener_tab_id: "t1" }),
          opener_tab_id: "t1",
          disposition: "popup",
          initiator: "page",
        }),
        h.next({
          type: "tab_updated",
          tab_id: "t2",
          patch: {
            loading: true,
            progress: 0.4,
            agent,
            security: {
              level: "warning",
              cert_checks: "ignored",
              mixed_content: false,
              source: "none",
            },
          },
        }),
        h.next({
          type: "find_updated",
          tab_id: "t2",
          find_seq: 3,
          matches: 7,
          active: 2,
          capped: false,
        }),
      ]),
    );
    let tab = selectShellTab(store.getState(), "runtime-a", "t2");
    expect(tab).toMatchObject({
      loading: true,
      progress: 0.4,
      agent,
      opener_tab_id: "t1",
      security: { level: "warning", cert_checks: "ignored" },
    });
    store.dispatch(
      applyShellEvents([
        h.next({ type: "tab_updated", tab_id: "t2", patch: { agent: null } }),
      ]),
    );
    tab = selectShellTab(store.getState(), "runtime-a", "t2");
    expect(tab?.agent).toBeNull();
    expect(tab?.progress).toBe(0.4);

    store.dispatch(
      applyShellEvents([
        h.next({
          type: "agent_activity",
          tab_id: "t2",
          chat_id: "chat-1",
          root_chat_id: null,
          batch_id: "batch-1",
          phase: "start",
        }),
        h.next({ type: "tab_closed", tab_id: "t2", reason: "page" }),
      ]),
    );
    const state = store.getState();
    expect(
      selectShellTabs(state, "runtime-a").map((item) => item.tab_id),
    ).toEqual(["t1"]);
    expect(selectAgentActivity(state, "runtime-a", "t2")).toBeUndefined();
    expect(selectShellFind(state, "runtime-a", "t2")).toBeUndefined();
    expect(selectShellResume(state)?.seq).toBe(h.seq);
  });

  it("requests a resync on a seq gap and ignores later events until a snapshot", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(applyShellEvents([h.snapshot([shellTab("t1")])]));
    expect(selectShellHealth(store.getState())).toBe("live");
    store.dispatch(
      applyShellEvents([
        h.at(2, { type: "tab_updated", tab_id: "t1", patch: { title: "Gap" } }),
        h.at(3, {
          type: "tab_updated",
          tab_id: "t1",
          patch: { title: "After" },
        }),
      ]),
    );
    let state = store.getState();
    expect(selectShellResyncRequested(state)).toBe(true);
    expect(selectShellHealth(state)).toBe("resyncing");
    expect(selectShellResume(state)).toBeUndefined();
    expect(selectShellTab(state, "runtime-a", "t1")?.title).toBe("Page t1");

    store.dispatch(
      applyShellEvents([
        h.at(3, {
          type: "snapshot",
          tabs: [shellTab("t1", { title: "Fresh" })],
          downloads: [],
        }),
      ]),
    );
    state = store.getState();
    expect(selectShellResyncRequested(state)).toBe(false);
    expect(selectShellHealth(state)).toBe("live");
    expect(selectShellTab(state, "runtime-a", "t1")?.title).toBe("Fresh");
  });

  it("requests a resync on an epoch or runtime change and on terminal events, and drops replays", () => {
    const cases = [
      shellHistory("runtime-a", 2).at(2, {
        type: "tab_closed",
        tab_id: "t1",
        reason: "user",
      }),
      shellHistory("runtime-b", 1).at(2, {
        type: "tab_closed",
        tab_id: "t1",
        reason: "user",
      }),
      shellHistory().at(2, {
        type: "runtime_changed",
        new_runtime_id: "runtime-c",
      }),
      shellHistory().at(2, { type: "resync" }),
    ];
    for (const event of cases) {
      const store = liveStore();
      const h = shellHistory();
      store.dispatch(applyShellEvents([h.snapshot([shellTab("t1")])]));
      store.dispatch(applyShellEvents([event]));
      const state = store.getState();
      expect(selectShellResyncRequested(state)).toBe(true);
      expect(selectShellTab(state, "runtime-a", "t1")).toBeDefined();
    }

    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1")]),
        h.next({ type: "tab_updated", tab_id: "t1", patch: { title: "Two" } }),
      ]),
    );
    store.dispatch(
      applyShellEvents([
        h.at(1, { type: "tab_updated", tab_id: "t1", patch: { title: "Old" } }),
      ]),
    );
    expect(selectShellResyncRequested(store.getState())).toBe(false);
    expect(selectShellTab(store.getState(), "runtime-a", "t1")?.title).toBe(
      "Two",
    );
  });

  it("tracks pending prompts per tab and keeps the pending object stable across other patches", () => {
    const store = liveStore();
    const h = shellHistory();
    const chooser = {
      chooser_id: "chooser-1",
      mode: "multiple" as const,
      accept: ["image/*"],
      directory: false,
      frame_origin: "https://example.test",
      opened_ms: 6,
    };
    const auth = {
      auth_id: "auth-1",
      origin: "https://example.test",
      realm: "Staff",
      scheme: "basic",
      is_proxy: false,
      retry: false,
      insecure: false,
      opened_ms: 7,
    };
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1"), shellTab("t2")]),
        h.next({ type: "dialog_opened", tab_id: "t1", dialog }),
        h.next({ type: "file_chooser_opened", tab_id: "t1", chooser }),
        h.next({ type: "auth_required", tab_id: "t2", auth }),
      ]),
    );
    const pending = selectShellPending(store.getState(), "runtime-a", "t1");
    expect(pending).toEqual({ dialog, chooser, auth: null });
    store.dispatch(
      applyShellEvents([
        h.next({ type: "tab_updated", tab_id: "t1", patch: { progress: 0.5 } }),
      ]),
    );
    expect(selectShellPending(store.getState(), "runtime-a", "t1")).toBe(
      pending,
    );
    store.dispatch(
      applyShellEvents([
        h.next({
          type: "dialog_closed",
          tab_id: "t1",
          dialog_id: "dialog-0",
          by: "user",
        }),
        h.next({
          type: "file_chooser_closed",
          tab_id: "t1",
          chooser_id: "chooser-1",
          by: "cancel",
        }),
        h.next({
          type: "auth_resolved",
          tab_id: "t2",
          auth_id: "auth-1",
          by: "user",
        }),
      ]),
    );
    const state = store.getState();
    expect(selectShellPending(state, "runtime-a", "t1")).toEqual({
      dialog,
      chooser: null,
      auth: null,
    });
    expect(selectShellPending(state, "runtime-a", "t2")).toEqual({
      dialog: null,
      chooser: null,
      auth: null,
    });
    expect(selectShellPending(state, "runtime-b", "t1").dialog).toBeNull();
  });

  it("orders downloads newest first and applies updates and removals", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([], [shellDownload("old", { started_ms: 1 })]),
        h.next({
          type: "download_updated",
          download: shellDownload("new", {
            started_ms: 5,
            state: "in_progress",
          }),
        }),
        h.next({
          type: "download_updated",
          download: shellDownload("old", { started_ms: 1, received_bytes: 3 }),
        }),
      ]),
    );
    let downloads = selectShellDownloads(store.getState(), "runtime-a");
    expect(downloads.map((item) => item.download_id)).toEqual(["new", "old"]);
    expect(downloads[1].received_bytes).toBe(3);
    store.dispatch(
      applyShellEvents([
        h.next({ type: "download_removed", download_id: "new" }),
      ]),
    );
    downloads = selectShellDownloads(store.getState(), "runtime-a");
    expect(downloads.map((item) => item.download_id)).toEqual(["old"]);
  });

  it("records agent activity per tab and rebuilds it from each snapshot", () => {
    const store = liveStore();
    const h = shellHistory();
    const step = { index: 2, action: "click", summary: "Submit" };
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1"), shellTab("t2")]),
        h.next({
          type: "agent_activity",
          tab_id: "t1",
          chat_id: "chat-1",
          root_chat_id: "root-1",
          batch_id: "batch-1",
          phase: "step",
          step,
        }),
        h.next({
          type: "agent_activity",
          tab_id: "t2",
          chat_id: "chat-1",
          root_chat_id: "root-1",
          batch_id: "batch-1",
          phase: "end",
          ok: true,
        }),
      ]),
    );
    let state = store.getState();
    expect(selectAgentActivity(state, "runtime-a", "t1")).toEqual({
      chat_id: "chat-1",
      root_chat_id: "root-1",
      batch_id: "batch-1",
      phase: "step",
      step,
      ok: null,
      seq: 1,
    });
    expect(selectAgentActivity(state, "runtime-a", "t2")).toMatchObject({
      phase: "end",
      ok: true,
      step: null,
      seq: 2,
    });
    store.dispatch(
      applyShellEvents([
        h.at(8, {
          type: "snapshot",
          tabs: [
            shellTab("t1", {
              agent: {
                chat_id: "chat-2",
                root_chat_id: null,
                batch_id: "batch-2",
                since_ms: 1,
                step: null,
              },
            }),
            shellTab("t2"),
          ],
          downloads: [],
        }),
      ]),
    );
    state = store.getState();
    expect(selectAgentActivity(state, "runtime-a", "t1")).toMatchObject({
      chat_id: "chat-2",
      batch_id: "batch-2",
      phase: "start",
      seq: 8,
    });
    expect(selectAgentActivity(state, "runtime-a", "t2")).toBeUndefined();
  });

  it("keeps the newest find result per tab across a snapshot of the same history only", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1")]),
        h.next({
          type: "find_updated",
          tab_id: "t1",
          find_seq: 4,
          matches: 3,
          active: 1,
          capped: false,
        }),
      ]),
    );
    store.dispatch(
      findResultReceived({
        runtime_id: "runtime-a",
        tab_id: "t1",
        find_seq: 3,
        matches: 9,
        active: 9,
        capped: true,
      }),
    );
    expect(selectShellFind(store.getState(), "runtime-a", "t1")).toEqual({
      find_seq: 4,
      matches: 3,
      active: 1,
      capped: false,
    });
    store.dispatch(
      findResultReceived({
        runtime_id: "runtime-a",
        tab_id: "t1",
        find_seq: 5,
        matches: 3,
        active: 2,
        capped: false,
      }),
    );
    store.dispatch(
      applyShellEvents([
        h.at(1, { type: "snapshot", tabs: [shellTab("t1")], downloads: [] }),
      ]),
    );
    expect(selectShellFind(store.getState(), "runtime-a", "t1")?.active).toBe(
      2,
    );
    store.dispatch(
      applyShellEvents([
        shellHistory("runtime-a", 2).snapshot([shellTab("t1")]),
      ]),
    );
    expect(
      selectShellFind(store.getState(), "runtime-a", "t1"),
    ).toBeUndefined();
  });

  it("clears every runtime for a snapshot without a runtime and never resumes it", () => {
    const store = liveStore();
    store.dispatch(
      applyShellEvents([shellHistory().snapshot([shellTab("t1")])]),
    );
    store.dispatch(applyShellEvents([shellHistory(null, 0).snapshot()]));
    const state = store.getState();
    expect(selectShellRuntimeId(state)).toBeNull();
    expect(selectShellTabs(state, "runtime-a")).toEqual([]);
    expect(selectShellResume(state)).toBeUndefined();
    expect(selectShellHealth(state)).toBe("live");
  });
});

describe("browserShellSlice agent activity follows TabState.agent", () => {
  const agent = (batch: string, chat = "chat-1") => ({
    chat_id: chat,
    root_chat_id: null,
    batch_id: batch,
    since_ms: 1,
    step: null,
  });
  const activity = (
    tabId: string,
    phase: "start" | "step" | "tab" | "end",
    batch = "batch-1",
  ) =>
    ({
      type: "agent_activity",
      tab_id: tabId,
      chat_id: "chat-1",
      root_chat_id: null,
      batch_id: batch,
      phase,
      ...(phase === "end" ? { ok: true } : {}),
    }) as const;

  it("drops the live activity of a tab the batch left, so only its recent history remains", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("A"), shellTab("B")]),
        h.next(activity("A", "start")),
        h.next({
          type: "tab_updated",
          tab_id: "A",
          patch: { agent: agent("batch-1") },
        }),
      ]),
    );
    expect(selectAgentActivity(store.getState(), "runtime-a", "A")?.phase).toBe(
      "start",
    );
    store.dispatch(
      applyShellEvents([
        h.next({ type: "tab_updated", tab_id: "A", patch: { agent: null } }),
        h.next(activity("B", "tab")),
        h.next(activity("B", "end")),
      ]),
    );
    const state = store.getState();
    expect(selectAgentActivity(state, "runtime-a", "A")).toBeUndefined();
    expect(selectAgentActivity(state, "runtime-a", "B")).toMatchObject({
      batch_id: "batch-1",
      phase: "end",
      ok: true,
    });
    const now = Date.now();
    expect(selectBrowserAgentRecentlyActive(state, "runtime-a", "A", now)).toBe(
      true,
    );
    for (const tabId of ["A", "B"])
      expect(
        selectBrowserAgentRecentlyActive(
          state,
          "runtime-a",
          tabId,
          now + 11_000,
        ),
      ).toBe(false);
  });

  it("keeps an end record when the release follows the end of the batch", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("A")]),
        h.next(activity("A", "start")),
        h.next({
          type: "tab_updated",
          tab_id: "A",
          patch: { agent: agent("batch-1") },
        }),
        h.next(activity("A", "end")),
        h.next({ type: "tab_updated", tab_id: "A", patch: { agent: null } }),
      ]),
    );
    expect(
      selectAgentActivity(store.getState(), "runtime-a", "A"),
    ).toMatchObject({ batch_id: "batch-1", phase: "end", seq: 3 });
  });

  it("shows the batch that holds the tab when another batch hands it over or ends there", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("A")]),
        h.next(activity("A", "start", "batch-1")),
        h.next({
          type: "tab_updated",
          tab_id: "A",
          patch: { agent: agent("batch-1") },
        }),
        h.next({
          type: "tab_updated",
          tab_id: "A",
          patch: { agent: agent("batch-2", "chat-2") },
        }),
      ]),
    );
    expect(
      selectAgentActivity(store.getState(), "runtime-a", "A"),
    ).toMatchObject({
      batch_id: "batch-2",
      chat_id: "chat-2",
      phase: "start",
      seq: 3,
    });
    store.dispatch(applyShellEvents([h.next(activity("A", "end", "batch-1"))]));
    expect(
      selectAgentActivity(store.getState(), "runtime-a", "A"),
    ).toMatchObject({ batch_id: "batch-2", chat_id: "chat-2", phase: "start" });
    expect(
      selectBrowserAgentRecentlyActive(
        store.getState(),
        "runtime-a",
        "A",
        Date.now() + 11_000,
      ),
    ).toBe(true);
  });
});

describe("browserShellSlice readiness after a reconnect", () => {
  it("is live on a resumed request but waits for the snapshot a fresh request owes", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(applyShellEvents([h.snapshot([shellTab("t1")])]));
    expect(selectShellHealth(store.getState())).toBe("live");

    store.dispatch(shellChannelClosed({}));
    store.dispatch(shellChannelConnecting());
    store.dispatch(shellChannelOpened({ snapshotRequired: false }));
    expect(selectShellHealth(store.getState())).toBe("live");

    store.dispatch(shellChannelClosed({}));
    store.dispatch(shellChannelConnecting());
    store.dispatch(shellChannelOpened({ snapshotRequired: true }));
    expect(selectShellHealth(store.getState())).toBe("connecting");
    store.dispatch(
      applyShellEvents([
        h.at(0, { type: "tab_updated", tab_id: "t1", patch: { title: "x" } }),
      ]),
    );
    expect(selectShellHealth(store.getState())).toBe("connecting");
    store.dispatch(applyShellEvents([shellHistory(null, 0).snapshot()]));
    expect(selectShellHealth(store.getState())).toBe("live");
  });
});

describe("browserShellSlice engine generations", () => {
  it("adopts the store's first engine identity as generation 1 and keeps it while only other settings change", () => {
    const store = liveStore();
    expect(selectShellGeneration(store.getState())).toBe(1);
    store.dispatch(
      applyShellEvents([shellHistory().snapshot([shellTab("t1")])]),
    );
    store.dispatch(updateConfig({ themeProps: { appearance: "light" } }));
    const state = store.getState();
    expect(selectShellGeneration(state)).toBe(1);
    expect(selectShellTab(state, "runtime-a", "t1")).toBeDefined();
  });

  it("starts a new generation and drops runtime state, prompts, downloads and the resume point on an engine change but keeps follow toggles", () => {
    const store = liveStore();
    const h = shellHistory();
    store.dispatch(followAgentSet({ leafId: "leaf-1", enabled: true }));
    store.dispatch(
      applyShellEvents([
        h.snapshot([shellTab("t1", { dialog })], [shellDownload("d1")]),
      ]),
    );
    store.dispatch(updateConfig({ lspUrl: "http://other-engine.test" }));
    let state = store.getState();
    expect(selectShellGeneration(state)).toBe(2);
    expect(selectShellTabs(state, "runtime-a")).toEqual([]);
    expect(selectShellPending(state, "runtime-a", "t1").dialog).toBeNull();
    expect(selectShellDownloads(state, "runtime-a")).toEqual([]);
    expect(selectShellResume(state)).toBeUndefined();
    expect(selectShellRuntimeId(state)).toBeUndefined();
    expect(selectShellHealth(state)).toBe("down");
    expect(selectFollowAgent(state, "leaf-1")?.enabled).toBe(true);
    store.dispatch(setApiKey("key-b"));
    store.dispatch(setApiKey("key-b"));
    state = store.getState();
    expect(selectShellGeneration(state)).toBe(3);
  });

  it("ignores events and channel changes stamped with an earlier generation", () => {
    const store = liveStore();
    store.dispatch(setApiKey("key-b"));
    const current = selectShellGeneration(store.getState());
    const h = shellHistory();
    store.dispatch(shellChannelOpened({ generation: current }));
    store.dispatch(applyShellEvents([h.snapshot([shellTab("t1")])], current));
    store.dispatch(
      applyShellEvents([h.snapshot([shellTab("stale")])], current - 1),
    );
    store.dispatch(
      shellChannelClosed({ error: "old", generation: current - 1 }),
    );
    store.dispatch(shellChannelStopped(current - 1));
    let state = store.getState();
    expect(
      selectShellTabs(state, "runtime-a").map((tab) => tab.tab_id),
    ).toEqual(["t1"]);
    expect(selectShellHealth(state)).toBe("live");
    store.dispatch(shellChannelClosed({ error: "now", generation: current }));
    state = store.getState();
    expect(selectShellHealth(state)).toBe("down");
  });
});

describe("browserShellSlice connection health", () => {
  it("is down until a channel connects and live only with an open channel and a snapshot", () => {
    const store = setUpStore();
    expect(selectShellHealth(store.getState())).toBe("down");
    store.dispatch(shellChannelConnecting());
    expect(selectShellHealth(store.getState())).toBe("connecting");
    store.dispatch(shellChannelOpened());
    expect(selectShellHealth(store.getState())).toBe("connecting");
    store.dispatch(
      applyShellEvents([shellHistory().snapshot([shellTab("t1")])]),
    );
    expect(selectShellHealth(store.getState())).toBe("live");
    const since = selectShellHealthSince(store.getState());
    store.dispatch(applyShellEvents([]));
    expect(selectShellHealthSince(store.getState())).toBe(since);

    store.dispatch(shellChannelClosed({ error: "boom" }));
    expect(selectShellHealth(store.getState())).toBe("down");
    store.dispatch(shellChannelConnecting());
    store.dispatch(shellChannelOpened());
    expect(selectShellHealth(store.getState())).toBe("live");

    store.dispatch(shellChannelClosed({}));
    expect(selectShellHealth(store.getState())).toBe("connecting");
    store.dispatch(shellChannelClosed({ error: "bad event", resync: true }));
    expect(selectShellResyncRequested(store.getState())).toBe(true);
    store.dispatch(shellChannelConnecting());
    expect(selectShellHealth(store.getState())).toBe("resyncing");
    store.dispatch(shellChannelStopped());
    expect(selectShellHealth(store.getState())).toBe("down");
  });
});

describe("browserShellSlice follow state", () => {
  it("stores follow, pause and removal per window leaf", () => {
    const store = setUpStore();
    store.dispatch(followAgentPaused({ leafId: "leaf-1", until_ms: 50 }));
    expect(selectFollowAgent(store.getState(), "leaf-1")).toBeUndefined();
    store.dispatch(followAgentSet({ leafId: "leaf-1", enabled: true }));
    store.dispatch(followAgentPaused({ leafId: "leaf-1", until_ms: 50 }));
    store.dispatch(followAgentSet({ leafId: "leaf-2", enabled: false }));
    expect(selectFollowAgent(store.getState(), "leaf-1")).toEqual({
      enabled: true,
      paused_until_ms: 50,
    });
    expect(selectFollowAgent(store.getState(), "leaf-2")?.enabled).toBe(false);
    store.dispatch(followAgentCleared("leaf-1"));
    expect(selectFollowAgent(store.getState(), "leaf-1")).toBeUndefined();
  });
});
