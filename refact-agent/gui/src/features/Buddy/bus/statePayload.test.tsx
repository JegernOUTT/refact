import { act as rtlAct, renderHook, waitFor } from "@testing-library/react";
import type { act as DomAct } from "react-dom/test-utils";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { describe, expect, it, vi } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import { setUpStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import { push } from "../../Pages/pagesSlice";
import { useBuddyStateBridge } from "./useBuddyStateBridge";
import {
  buddySlice,
  setBuddySpeechDecisions,
  setBuddyStateProjection,
} from "../buddySlice";
import { BuddyPayloadError } from "./envelope";
import { parseBuddyStateDelta, parseBuddyStateSnapshot } from "./statePayload";

const act = rtlAct as typeof DomAct;

const header = { schema_version: 1, revision: 4 };
const draft = {
  id: "draft-1",
  kind: "skill",
  title: "Draft",
  created_at: "2026-01-01T00:00:00Z",
  expires_at: "2026-02-01T00:00:00Z",
};
const fullDraft = { ...draft, yaml_or_json: "body", explanation: "private" };
const state = {
  identity: { name: "Pixel", created_at: "", palette_index: 0 },
  progression: { stage: 0, stage_name: "Egg", level: 1, xp: 2, xp_next: 20 },
  semantic: {
    mood: "Playful",
    focus: "helping",
    headline: "",
    last_active: "",
  },
};
const entry = {
  id: "entry-1",
  title: "Conversation",
  kind: "chat",
  status: "active",
  created_at: "",
  updated_at: "",
  message_count: 1,
  icon: "chat",
  badge: null,
};
const snapshot = {
  ...header,
  enabled: true,
  service: "ready",
  snapshot: {
    enabled: true,
    state,
    settings: { enabled: true },
    active_drafts: [fullDraft],
  },
  speech_decisions: [],
  activities: [],
  conversations: { entries: [entry], diagnostics: null },
  receipts: { receipts: [], next_after: 5, authority: "work_items" },
  briefing: { briefing: null, authority: "legacy" },
  opportunities: { opportunities: [], next_after: null, authority: "legacy" },
  truncated: true,
};

function delta(event: unknown) {
  return parseBuddyStateDelta({ ...header, event });
}

describe("buddy.state", () => {
  it("hydrates the state-only projection, excluding draft content", () => {
    const parsed = parseBuddyStateSnapshot(snapshot);
    expect(parsed.body.snapshot.active_drafts).toEqual([draft]);
    expect(parsed.body.receipts.next_after).toBe(5);
    const state = buddySlice.reducer(
      undefined,
      setBuddyStateProjection(parsed),
    );
    expect(state.loaded).toBe(true);
    expect(state.stateProjection?.revision).toBe(4);
    expect(state.stateProjection?.body.truncated).toBe(true);
    expect(state.activeDrafts).toEqual([draft]);
    expect(state.conversations).toEqual([entry]);
  });

  it("keeps persisted legacy conversation kinds", () => {
    const legacy = { ...entry, kind: "analysis" };
    const parsed = parseBuddyStateSnapshot({
      ...snapshot,
      conversations: { ...snapshot.conversations, entries: [legacy] },
    });
    expect(parsed.body.conversations.entries).toEqual([legacy]);
  });

  it("applies speech decisions from a delta as the current journal", () => {
    const starting = buddySlice.reducer(
      undefined,
      setBuddyStateProjection(parseBuddyStateSnapshot(snapshot)),
    );
    const decisions = [
      {
        at: "",
        allowed: false,
        reason: "quiet_hours",
        preview: "",
        source: "runtime",
      },
    ];
    const payload = delta({ event_type: "SpeechDecisionsUpdated", decisions });
    expect(payload.event).toEqual([
      { event_type: "SpeechDecisionsUpdated", decisions },
    ]);
    const updated = buddySlice.reducer(
      starting,
      setBuddySpeechDecisions(decisions),
    );
    expect(updated.stateProjection?.body.speech_decisions).toEqual(decisions);
    expect(updated.snapshot?.state.speech_decisions).toEqual(decisions);
  });

  it("does not surface the synthetic snapshot as a ready service", () => {
    const parsed = parseBuddyStateSnapshot({
      ...snapshot,
      enabled: false,
      service: "uninitialized",
    });
    const state = buddySlice.reducer(
      undefined,
      setBuddyStateProjection(parsed),
    );
    expect(state.loaded).toBe(true);
    expect(state.snapshot).toBeNull();
    expect(state.activeDrafts).toEqual([]);
  });

  it("rejects invalid revisions and malformed known snapshot fields", () => {
    expect(() => parseBuddyStateSnapshot({ ...snapshot, revision: 0 })).toThrow(
      BuddyPayloadError,
    );
    expect(() =>
      parseBuddyStateSnapshot({ ...snapshot, snapshot: null }),
    ).toThrow(BuddyPayloadError);
    expect(() =>
      parseBuddyStateSnapshot({
        ...snapshot,
        receipts: { ...snapshot.receipts, next_after: "5" },
      }),
    ).toThrow(BuddyPayloadError);
  });

  it("keeps known events in wire order and ignores unknown tags", () => {
    expect(delta({ event_type: "FutureEvent" }).event).toEqual([]);
    expect(delta({ event_type: "__proto__" }).event).toEqual([]);
    expect(
      delta({
        event_type: "Batch",
        events: [
          { event_type: "DraftCreated", draft: fullDraft },
          { event_type: "FutureEvent" },
          { event_type: "DraftConsumed", draft_id: draft.id, kind: draft.kind },
          { event_type: "DraftCreated", draft },
          { event_type: "DraftRemoved", draft_id: draft.id },
        ],
      }).event,
    ).toEqual([
      { event_type: "DraftCreated", draft },
      { event_type: "DraftConsumed", draft_id: draft.id },
      { event_type: "DraftCreated", draft },
      { event_type: "DraftRemoved", draft_id: draft.id },
    ]);
  });

  it("bounds a batch and never accepts a malformed known event", () => {
    const events = Array.from({ length: 64 }, () => ({
      event_type: "FutureEvent",
    }));
    expect(delta({ event_type: "Batch", events }).event).toEqual([]);
    expect(() =>
      delta({ event_type: "Batch", events: [...events, ...events] }),
    ).toThrow(BuddyPayloadError);
    expect(() =>
      delta({
        event_type: "Batch",
        events: [{ event_type: "Batch", events: [] }],
      }),
    ).toThrow(BuddyPayloadError);
    expect(() => delta({ event_type: "DraftRemoved", draft_id: null })).toThrow(
      BuddyPayloadError,
    );
    expect(() =>
      delta({
        event_type: "NavigationRequest",
        page: { type: "task_workspace" },
      }),
    ).toThrow(BuddyPayloadError);
  });

  it("retains editorial metadata but not passive content on either wire path", () => {
    const speech = {
      id: "speech-1",
      text: "Synthetic passive editorial text",
      mood: "happy",
      scope: "panel",
      persistent: true,
      ttl_seconds: 20,
      created_at: "",
      controls: [
        {
          id: "passive",
          label: "Not allowed",
          action: "none",
          style: "primary",
        },
      ],
      dedupe_key: "passive-dedupe",
      editorial_delivery_required: true,
    };
    const redacted = {
      ...speech,
      text: "",
      controls: [],
      dedupe_key: undefined,
    };
    const state = parseBuddyStateSnapshot({
      ...snapshot,
      snapshot: { ...snapshot.snapshot, active_speech: speech },
    });
    expect(state.body.snapshot.active_speech).toMatchObject(redacted);
    expect(delta({ event_type: "SpeechUpdated", speech }).event).toMatchObject([
      {
        event_type: "SpeechUpdated",
        speech: redacted,
      },
    ]);
    expect(
      delta({
        event_type: "SpeechUpdated",
        speech: { ...redacted, controls: undefined },
      }).event,
    ).toMatchObject([{ event_type: "SpeechUpdated", speech: redacted }]);
    const legacy = { ...speech, editorial_delivery_required: false };
    expect(
      delta({ event_type: "SpeechUpdated", speech: legacy }).event,
    ).toMatchObject([{ event_type: "SpeechUpdated", speech: legacy }]);
    expect(() =>
      delta({
        event_type: "SpeechUpdated",
        speech: { ...legacy, controls: undefined },
      }),
    ).toThrow(BuddyPayloadError);
  });
});

describe("Buddy state bridge", () => {
  it("retains the snapshot and dispatches a duplicate navigation revision only once", async () => {
    const bus = coreBusFixture([{ topic: "buddy.state", payload: snapshot }]);
    server.use(...bus.handlers);
    const store = setUpStore({
      config: {
        host: "web",
        lspUrl: "http://127.0.0.1:18123",
        lspPort: 18123,
        themeProps: {},
      },
    });
    const dispatch = vi.spyOn(store, "dispatch");
    const wrapper = ({ children }: PropsWithChildren) => (
      <Provider store={store}>{children}</Provider>
    );
    const mounted = renderHook(() => useBuddyStateBridge(true), { wrapper });
    try {
      act(() => {
        store.dispatch(startEventBus());
      });
      await waitFor(() =>
        expect(store.getState().buddy.stateProjection?.revision).toBe(4),
      );
      expect(dispatch.mock.calls.some(([action]) => push.match(action))).toBe(
        false,
      );
      const navigation = {
        topic: "buddy.state" as const,
        type: "delta" as const,
        payload: {
          ...header,
          revision: 5,
          event: {
            event_type: "Batch",
            events: [
              { event_type: "NavigationRequest", page: { type: "stats" } },
            ],
          },
        },
      };
      act(() => {
        bus.push(navigation);
        bus.push(navigation);
        bus.push({
          ...navigation,
          payload: {
            ...header,
            revision: 6,
            event: { event_type: "FutureEvent" },
          },
        });
      });
      await waitFor(() =>
        expect(store.getState().buddy.stateProjection?.revision).toBe(6),
      );
      expect(store.getState().buddy.snapshot?.state.identity.name).toBe(
        "Pixel",
      );
      expect(store.getState().buddy.activeDrafts).toEqual([draft]);
      expect(store.getState().buddy.conversations).toEqual([entry]);
      expect(
        dispatch.mock.calls.flatMap(([action]) =>
          push.match(action) ? [action.payload] : [],
        ),
      ).toEqual([{ name: "stats dashboard" }]);
      expect(store.getState().pages.at(-1)).toEqual({
        name: "stats dashboard",
      });
      expect(bus.controls.flatMap((control) => control.reset ?? [])).toEqual(
        [],
      );
    } finally {
      mounted.unmount();
      store.dispatch(stopEventBus());
      dispatch.mockRestore();
    }
  });
});
