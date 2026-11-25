import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { render, waitFor } from "../utils/test-utils";
import { createElement } from "react";
import { setUpStore } from "../app/store";
import { server } from "../utils/mockServer";
import {
  buddySlice,
  defaultBuddyPulse,
  enqueueRuntimeEvent,
  setBuddySnapshot,
} from "../features/Buddy/buddySlice";
import { useBuddyStateBridge } from "../features/Buddy/bus/useBuddyStateBridge";
import { buddyApi } from "../services/refact/buddy";
import type { BuddyPulse, BuddyRuntimeEvent } from "../features/Buddy/types";
import {
  makeSnapshot,
  makeSliceOpportunity as makeOpportunity,
} from "../features/Buddy/__tests__/buddyHomeFixtures";
import {
  attachBuddyTestBus,
  buddyStateFrame,
  withBuddyWebConfig,
} from "../features/Buddy/__tests__/buddyStateBusFixture";

function Bridge() {
  useBuddyStateBridge(true);
  return null;
}

function makeProvidedPulse(): BuddyPulse {
  return {
    ...defaultBuddyPulse(),
    generated_at: "2024-01-01T00:00:00Z",
    tasks: { total: 3, stuck: 1, abandoned: 0, by_status: { active: 3 } },
  };
}

function observePassiveBuddyRequests() {
  const reads: string[] = [];
  server.use(
    http.get(/\/v1\/buddy(?:\/|$)/, ({ request }) => {
      reads.push(new URL(request.url).pathname);
      return HttpResponse.json(null, { status: 410 });
    }),
  );
  return reads;
}

function mountStateBus(snapshot = makeSnapshot(), withHeartbeat = false) {
  const store = setUpStore({ config: withBuddyWebConfig() });
  const bus = attachBuddyTestBus(
    store,
    [buddyStateFrame(snapshot)],
    undefined,
    withHeartbeat,
  );
  render(createElement(Bridge), { store });
  return { store, bus };
}

afterEach(() => vi.useRealTimers());

describe("buddy frontend state hardening", () => {
  it("hydrates Redux opportunities from the authoritative bus envelope", async () => {
    const opportunities = [
      makeOpportunity({ id: "opp-1" }),
      makeOpportunity({ id: "opp-2" }),
    ];
    const { store } = mountStateBus(makeSnapshot(undefined, { opportunities }));
    await waitFor(() =>
      expect(store.getState().buddy.opportunities).toEqual(opportunities),
    );
    expect(
      store.getState().buddy.stateProjection?.body.opportunities.opportunities,
    ).toEqual(opportunities);
  });

  it("receives changed opportunities after accepting without refetching", async () => {
    const reads = observePassiveBuddyRequests();
    const accepted = makeOpportunity({ id: "opp-1", status: "accepted" });
    const { store, bus } = mountStateBus(
      makeSnapshot(undefined, {
        opportunities: [makeOpportunity({ id: "opp-1" })],
      }),
    );
    await waitFor(() =>
      expect(store.getState().buddy.opportunities[0]?.status).toBe("new"),
    );
    const writes: unknown[] = [];
    server.use(
      http.post("*/v1/buddy/opportunities/:id/accept", async ({ request }) => {
        writes.push(await request.json());
        bus.push(
          buddyStateFrame(
            makeSnapshot(undefined, { opportunities: [accepted] }),
            {},
            2,
          ),
        );
        return HttpResponse.json({
          snapshot: makeSnapshot(),
          action_result: { kind: "open_page", navigate_to: { type: "buddy" } },
        });
      }),
    );
    await act(async () => {
      await store
        .dispatch(
          buddyApi.endpoints.acceptOpportunity.initiate({
            id: "opp-1",
            action_index: 0,
          }),
        )
        .unwrap();
    });
    await waitFor(() =>
      expect(store.getState().buddy.opportunities).toEqual([accepted]),
    );
    expect(writes).toEqual([{ action_index: 0 }]);
    expect(reads).toEqual([]);
  });

  it("resets a gapped subscription and replaces retained state without a passive read", async () => {
    const reads = observePassiveBuddyRequests();
    const original = makeOpportunity({ id: "old" });
    const replacement = makeOpportunity({ id: "replacement" });
    const { store, bus } = mountStateBus(
      makeSnapshot(undefined, { opportunities: [original] }),
    );
    await waitFor(() =>
      expect(store.getState().buddy.opportunities).toEqual([original]),
    );
    bus.push({
      topic: "buddy.state",
      type: "delta",
      epoch: "epoch-lost",
      payload: {
        schema_version: 1,
        revision: 2,
        event: {
          event_type: "OpportunityProduced",
          opportunity: makeOpportunity({ id: "orphaned" }),
        },
      },
    });
    await waitFor(() =>
      expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual([
        {
          topic: "buddy.state",
          scope: { kind: "project", project_id: "project-test" },
        },
      ]),
    );
    expect(store.getState().buddy.opportunities).toEqual([original]);
    bus.push({
      ...buddyStateFrame(
        makeSnapshot(undefined, { opportunities: [replacement] }),
        {},
        3,
      ),
      epoch: "epoch-lost",
    });
    await waitFor(() =>
      expect(store.getState().buddy.opportunities).toEqual([replacement]),
    );
    expect(store.getState().buddy.stateProjection?.revision).toBe(3);
    expect(bus.requests).toHaveLength(1);
    expect(reads).toEqual([]);
  });

  it("stays on one bus with no passive reads across five idle minutes, focus, visibility and online changes", async () => {
    const reads = observePassiveBuddyRequests();
    vi.useFakeTimers();
    const { store, bus } = mountStateBus(undefined, true);
    await vi.waitFor(() =>
      expect(store.getState().buddy.stateProjection?.revision).toBe(1),
    );
    const controls = bus.controls.length;
    const start = Date.now();
    const visibility = vi.spyOn(document, "visibilityState", "get");
    try {
      for (let i = 0; i < 20; i += 1) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(15_000);
          bus.heartbeat?.();
          if (i === 4) {
            visibility.mockReturnValue("hidden");
            document.dispatchEvent(new Event("visibilitychange"));
            window.dispatchEvent(new Event("blur"));
          }
          if (i === 8) {
            visibility.mockReturnValue("visible");
            document.dispatchEvent(new Event("visibilitychange"));
            window.dispatchEvent(new Event("focus"));
            window.dispatchEvent(new Event("online"));
          }
          await vi.advanceTimersByTimeAsync(0);
        });
      }
    } finally {
      visibility.mockRestore();
    }
    expect(Date.now() - start).toBe(300_000);
    expect(reads).toEqual([]);
    expect(bus.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(controls);
    expect(store.getState().buddy.stateProjection?.revision).toBe(1);
  });

  it("pulse_normalization_uses_default_when_missing", () => {
    const state = buddySlice.reducer(
      undefined,
      setBuddySnapshot(makeSnapshot()),
    );

    expect(state.pulse).toEqual(defaultBuddyPulse());
  });

  it("pulse_normalization_uses_provided_when_present", () => {
    const pulse = makeProvidedPulse();
    const state = buddySlice.reducer(
      undefined,
      setBuddySnapshot(makeSnapshot(pulse)),
    );

    expect(state.pulse).toEqual(pulse);
  });

  it("signal_type_error_is_valid_runtime_event", () => {
    const event: BuddyRuntimeEvent = {
      id: "runtime-error",
      signal_type: "error",
      title: "Runtime error",
      source: "test",
      status: "failed",
      priority: "high",
      created_at: "2024-01-01T00:00:00Z",
    };
    const state = buddySlice.reducer(undefined, enqueueRuntimeEvent(event));

    expect(state.runtimeQueue[0].signal_type).toBe("error");
  });
});
