import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { browserApi } from "../../services/refact/browser";
import { subscribeToBus } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import { waitFor } from "../../utils/test-utils";
import { selectProjectTabToolViewport } from "./browserSlice";
import {
  browserStatusInterest,
  selectBrowserStatusProjection,
} from "./browserViews";

const tab = (tabId: string, override?: boolean) => ({
  tab_id: tabId,
  url: `https://example.test/${tabId}`,
  title: tabId,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
  ...(override === undefined ? {} : { tool_viewport_override: override }),
});

const status = (
  runtimeId: string,
  tabs: ReturnType<typeof tab>[],
  extra: Record<string, unknown> = {},
) => ({
  project_id: browserTestProjectId,
  running: true,
  connected: true,
  runtime_id: runtimeId,
  active_tab: null,
  tabs,
  ...extra,
});

const OVERRIDE = { applied: false, reason: "tool_viewport_override_active" };
const APPLIED = { applied: true, reason: null };
const DENIED = { applied: false, reason: "pane_owned_by_another_viewer" };

function engine() {
  let current: Record<string, unknown> = status("runtime-a", [
    tab("tab-1", false),
  ]);
  let answer: Record<string, unknown> = APPLIED;
  const bus = browserEventBus();
  let started: AppStore | undefined;
  server.use(
    http.post("*/v1/browser/project/resize", () => HttpResponse.json(answer)),
  );
  return {
    status: (next: Record<string, unknown>) => {
      current = next;
    },
    resize: (next: Record<string, unknown>) => {
      answer = next;
    },
    /** Pushes the current status on the bus and waits until the store received it. */
    push: async (store: AppStore) => {
      if (started !== store) {
        store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
        bus.start(store);
        started = store;
      }
      const before = selectBrowserStatusProjection(store.getState())?.frame;
      bus.status(current);
      await waitFor(() => {
        const frame = selectBrowserStatusProjection(store.getState())?.frame;
        expect(frame?.type).toBe("snapshot");
        expect(frame).not.toBe(before);
      });
    },
  };
}

const resize = (store: AppStore, runtimeId = "runtime-a", tabId = "tab-1") =>
  store
    .dispatch(
      browserApi.endpoints.projectBrowserResize.initiate({
        width: 800,
        height: 400,
        device_scale_factor: 1,
        runtime_id: runtimeId,
        tab_id: tabId,
        viewer_id: "viewer",
      }),
    )
    .unwrap();

const flag = (store: AppStore, runtimeId = "runtime-a", tabId = "tab-1") =>
  selectProjectTabToolViewport(store.getState(), runtimeId, tabId);

describe("project tab tool viewport evidence", () => {
  it("records the flag of every tab of a fresh status", async () => {
    const double = engine();
    double.status(
      status("runtime-a", [tab("tab-1", true), tab("tab-2", false)]),
    );
    const store = setUpStore();
    await double.push(store);
    expect(flag(store, "runtime-a", "tab-1")).toBe(true);
    expect(flag(store, "runtime-a", "tab-2")).toBe(false);
    expect(flag(store, "runtime-a", "tab-3")).toBe(false);
  });

  it("reports false without a runtime or for another runtime", async () => {
    const double = engine();
    double.status(status("runtime-a", [tab("tab-1", true)]));
    const store = setUpStore();
    await double.push(store);
    expect(
      selectProjectTabToolViewport(store.getState(), undefined, "tab-1"),
    ).toBe(false);
    expect(flag(store, "runtime-b")).toBe(false);
  });

  it("never records the flag of a cached busy snapshot", async () => {
    const double = engine();
    double.status(status("runtime-a", [tab("tab-1", true)], { busy: true }));
    const store = setUpStore();
    await double.push(store);
    expect(flag(store)).toBe(false);
  });

  it("lets the newest of a status and a resize answer win, in both orders", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1", false)]));
    await double.push(store);
    double.resize(OVERRIDE);
    await resize(store);
    expect(flag(store)).toBe(true);
    double.status(status("runtime-a", [tab("tab-1", false)]));
    await double.push(store);
    expect(flag(store)).toBe(false);
    double.status(status("runtime-a", [tab("tab-1", true)]));
    await double.push(store);
    expect(flag(store)).toBe(true);
    double.resize(APPLIED);
    await resize(store);
    expect(flag(store)).toBe(false);
  });

  it("keeps the flag when a resize answer carries no evidence about it", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1", true)]));
    await double.push(store);
    double.resize(DENIED);
    await resize(store);
    expect(flag(store)).toBe(true);
  });

  it("keeps the evidence of a resize answer when a legacy status does not mention the flag", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1")]));
    await double.push(store);
    double.resize(OVERRIDE);
    await resize(store);
    await double.push(store);
    expect(flag(store)).toBe(true);
  });

  it("records a resize answer for a tab that no fresh status has listed yet", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1", true)], { busy: true }));
    await double.push(store);
    double.resize(OVERRIDE);
    await resize(store);
    expect(flag(store)).toBe(true);
  });

  it("ignores a resize answer for another runtime and does not create state for it", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1", false)]));
    await double.push(store);
    double.resize(OVERRIDE);
    await resize(store, "runtime-old");
    expect(flag(store)).toBe(false);
    expect(flag(store, "runtime-old")).toBe(false);
    expect(store.getState().browser.projectInput?.runtimeId).toBe("runtime-a");
  });

  it("forgets the evidence of a closed tab and of a replaced runtime", async () => {
    const double = engine();
    const store = setUpStore();
    double.status(status("runtime-a", [tab("tab-1", true)]));
    await double.push(store);
    double.status(status("runtime-a", [tab("tab-2", false)]));
    await double.push(store);
    double.status(status("runtime-a", [tab("tab-1"), tab("tab-2", false)]));
    await double.push(store);
    expect(flag(store)).toBe(false);
    double.status(status("runtime-a", [tab("tab-1", true)]));
    await double.push(store);
    double.status(status("runtime-b", [tab("tab-1")]));
    await double.push(store);
    expect(flag(store, "runtime-a")).toBe(false);
    expect(flag(store, "runtime-b")).toBe(false);
  });
});
