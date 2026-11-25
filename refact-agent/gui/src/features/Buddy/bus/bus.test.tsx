import type { act as DomAct } from "react-dom/test-utils";
import {
  act as rtlAct,
  cleanup,
  renderHook,
  waitFor,
} from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import { setUpStore, type AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import {
  BuddyPayloadError,
  parseBuddyDeltaEnvelope,
  parseBuddySnapshotEnvelope,
} from "./envelope";
import {
  selectBuddyOperatorStatus,
  useBuddyOperatorStatus,
} from "./operatorStatus";
import { useBuddyProjection } from "./useBuddyProjection";

const act = rtlAct as typeof DomAct;

const operatorStatus = {
  schema_version: 1,
  mode: "disabled",
  features: {
    storage: false,
    actions: false,
    supervision: false,
    improvement: false,
    editorial: false,
  },
  project: null,
  worker: null,
};

const stores: AppStore[] = [];
function createWrapper() {
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "http://127.0.0.1:8001",
      lspPort: 8001,
      themeProps: {},
    },
  });
  stores.push(store);
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  return { store, wrapper };
}

afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  cleanup();
});

describe("Buddy payload envelopes", () => {
  it("splits the snapshot header from the topic body", () => {
    expect(
      parseBuddySnapshotEnvelope(
        { schema_version: 1, revision: 3, rows: [1] },
        (body) => body,
      ),
    ).toEqual({ schema_version: 1, revision: 3, body: { rows: [1] } });
  });

  it.each([
    ["wrong schema", { schema_version: 2, revision: 1 }],
    ["missing revision", { schema_version: 1 }],
    ["zero revision", { schema_version: 1, revision: 0 }],
    ["fractional revision", { schema_version: 1, revision: 1.5 }],
    ["string revision", { schema_version: 1, revision: "1" }],
    ["array", [1, 2]],
    ["null", null],
  ])("rejects a snapshot with %s", (_name, value) => {
    expect(() => parseBuddySnapshotEnvelope(value, (body) => body)).toThrow(
      BuddyPayloadError,
    );
  });

  it("requires an event in a delta and validates the header", () => {
    expect(
      parseBuddyDeltaEnvelope(
        { schema_version: 1, revision: 4, event: { event_type: "x" } },
        (event) => event,
      ),
    ).toEqual({
      schema_version: 1,
      revision: 4,
      event: { event_type: "x" },
    });
    expect(() =>
      parseBuddyDeltaEnvelope({ schema_version: 1, revision: 4 }, (e) => e),
    ).toThrow(BuddyPayloadError);
    expect(() =>
      parseBuddyDeltaEnvelope(
        { schema_version: 3, revision: 4, event: 1 },
        (e) => e,
      ),
    ).toThrow(BuddyPayloadError);
  });
});

describe("Buddy bus projections", () => {
  it("delivers a parsed snapshot, then replaces it with the next one", async () => {
    const bus = coreBusFixture([
      {
        topic: "buddy.operator",
        payload: { schema_version: 1, revision: 1, status: operatorStatus },
      },
    ]);
    server.use(...bus.handlers);
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(() => useBuddyOperatorStatus(), { wrapper });
    expect(result.current.currentData).toBeUndefined();
    act(() => {
      store.dispatch(startEventBus());
    });
    await waitFor(() =>
      expect(result.current.currentData?.mode).toBe("disabled"),
    );
    expect(selectBuddyOperatorStatus(store.getState())).toMatchObject({
      status: { mode: "disabled" },
      failed: false,
    });
    await act(async () => {
      await Promise.resolve();
      bus.push({
        topic: "buddy.operator",
        payload: {
          schema_version: 1,
          revision: 2,
          status: {
            ...operatorStatus,
            mode: "unavailable",
            unavailable_reason: {
              kind: "not_attempted",
              detail:
                "Buddy needs an open project before it can open saved work.",
            },
          },
        },
      });
    });
    await waitFor(() =>
      expect(result.current.currentData?.mode).toBe("unavailable"),
    );
    expect(bus.requests).toHaveLength(1);
  });

  it("reports a payload that violates the envelope as an error instead of data", async () => {
    const bus = coreBusFixture([
      { topic: "buddy.attention", payload: { schema_version: 9, revision: 1 } },
    ]);
    server.use(...bus.handlers);
    const { store, wrapper } = createWrapper();
    const { result } = renderHook(
      () => useBuddyProjection("buddy.attention", (body) => body),
      { wrapper },
    );
    act(() => {
      store.dispatch(startEventBus());
    });
    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(result.current.currentData).toBeUndefined();
  });
});
