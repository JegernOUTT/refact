import { act as rtlAct, renderHook } from "@testing-library/react";
import { type PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";
import { mockChatBus, PROJECT } from "../../../__tests__/chatBusFixture";
import { setUpStore } from "../../../app/store";
import {
  COLLABORATION_REFRESH_SPACING_MS,
  useCollaborationEvents,
} from "../../../features/Collaboration/useCollaborationEvents";
import { canSubscribe, setEventBusAccount } from "./account";
import { cacheBusProjection } from "./client";
import { parseBusFrame, type BusFrame, type TopicKey } from "./protocol";
import { startEventBus, stopEventBus } from "./store";

const act = rtlAct as unknown as (
  callback: () => Promise<void>,
) => Promise<void>;

const lane = (chat_id: string) =>
  ({
    topic: "chat.collaboration",
    scope: { kind: "project", project_id: PROJECT, chat_id },
  }) satisfies TopicKey;

function setup(chatId: string) {
  vi.useFakeTimers();
  const bus = mockChatBus();
  const store = setUpStore({
    config: {
      host: "web",
      lspPort: 0,
      lspUrl: "http://fixture.test",
      themeProps: {},
    },
  });
  const refresh = vi.fn();
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  const hook = renderHook(
    ({ id }: { id: string }) => {
      useCollaborationEvents(id, refresh);
    },
    { wrapper, initialProps: { id: chatId } },
  );
  const settle = (ms = 0) =>
    act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  const cut = (
    chatId: string,
    seq: string,
    payload: unknown,
    epoch = "lane-a",
  ): BusFrame => ({
    v: 1,
    ...lane(chatId),
    epoch,
    seq,
    subscription_revision: bus.streams.at(-1)?.revision ?? 0,
    type: "snapshot",
    payload,
  });
  const laneControls = () =>
    bus.controls.filter(
      (control) =>
        control.replace?.some((key) => key.topic === "chat.collaboration"),
    );
  return { bus, store, refresh, hook, settle, cut, laneControls };
}

afterEach(() => {
  setEventBusAccount(null);
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("chat.collaboration wire contract", () => {
  it("accepts only an invalidation payload and is a private, uncached chat lane", () => {
    const frame = {
      v: 1,
      ...lane("chat-a"),
      epoch: "e",
      seq: "0",
      subscription_revision: 1,
      type: "snapshot",
    };
    for (const payload of [
      { revision: null, presence: 0 },
      { revision: 7, presence: 3 },
    ])
      expect(parseBusFrame({ ...frame, payload }).payload).toEqual(payload);
    for (const payload of [
      { revision: 1, presence: 0, inbox_accounts: ["acct"] },
      { revision: 1, presence: 0, body: "private" },
      { revision: -1, presence: 0 },
      { revision: 1 },
    ])
      expect(() => parseBusFrame({ ...frame, payload })).toThrow();
    expect(() =>
      parseBusFrame({ ...frame, scope: { kind: "project", project_id: "p" } }),
    ).toThrow();
    expect(cacheBusProjection(lane("chat-a"))).toBe(false);
    setEventBusAccount({ id: "member", role: "user" });
    expect(canSubscribe("chat.collaboration")).toBe(true);
  });
});

describe("useCollaborationEvents", () => {
  it("subscribes the chat lane and refreshes once per cut, coalescing bursts", async () => {
    const { bus, store, refresh, hook, settle, cut, laneControls } =
      setup("chat-a");
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(laneControls().at(-1)?.replace).toContainEqual(lane("chat-a"));
      bus.emit(cut("chat-a", "0", { revision: null, presence: 0 }));
      await settle();
      expect(refresh).toHaveBeenCalledTimes(1);

      for (const [seq, presence] of [
        ["1", 1],
        ["2", 2],
        ["3", 3],
      ] as const)
        bus.emit(cut("chat-a", seq, { revision: 4, presence }));
      await settle();
      expect(refresh).toHaveBeenCalledTimes(1);
      await settle(COLLABORATION_REFRESH_SPACING_MS);
      expect(refresh).toHaveBeenCalledTimes(2);

      // A cut for another chat never refreshes this one; nor does a pending call survive unmount.
      bus.emit(cut("chat-b", "4", { revision: 9, presence: 0 }));
      bus.emit(cut("chat-a", "4", { revision: 5, presence: 3 }));
      await settle();
      hook.unmount();
      await settle(COLLABORATION_REFRESH_SPACING_MS * 4);
      expect(refresh).toHaveBeenCalledTimes(2);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("is disabled by an empty chat id", async () => {
    const { bus, store, refresh, settle, laneControls } = setup("");
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(bus.controls.length).toBeGreaterThan(0);
      expect(laneControls()).toEqual([]);
      expect(refresh).not.toHaveBeenCalled();
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("never refreshes a denied lane and does not retry it in a loop", async () => {
    const { bus, store, refresh, settle, laneControls } = setup("private");
    setEventBusAccount({ id: "member", role: "user" });
    bus.rejectAdmission("private", "unauthorized");
    store.dispatch(startEventBus());
    try {
      await settle();
      // Within one connection a refused lane stays refused; it is not re-requested.
      await settle(30_000);
      expect(laneControls()).toHaveLength(1);
      expect(bus.controls.at(-1)?.replace ?? []).not.toContainEqual(
        lane("private"),
      );
      expect(bus.streams).toHaveLength(1);
      expect(refresh).not.toHaveBeenCalled();
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("takes a fresh cut after a reconnect and refreshes again without reusing a cursor", async () => {
    const { bus, store, refresh, settle, cut, laneControls } = setup("chat-a");
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.emit(cut("chat-a", "5", { revision: 2, presence: 0 }));
      await settle();
      expect(refresh).toHaveBeenCalledTimes(1);

      bus.end();
      await settle(1_000);
      expect(bus.streams).toHaveLength(2);
      const resubscribed = laneControls()
        .at(-1)
        ?.replace?.find((key) => key.topic === "chat.collaboration");
      expect(resubscribed).toEqual(lane("chat-a"));
      expect(resubscribed).not.toHaveProperty("cursor");

      // The same cut on the new connection is accepted: every connection resyncs over HTTP.
      bus.emit(cut("chat-a", "5", { revision: 2, presence: 0 }));
      await settle(COLLABORATION_REFRESH_SPACING_MS);
      expect(refresh).toHaveBeenCalledTimes(2);
      expect(bus.streams).toHaveLength(2);
    } finally {
      store.dispatch(stopEventBus());
    }
  });
});
