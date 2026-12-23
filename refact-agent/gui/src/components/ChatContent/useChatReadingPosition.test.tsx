import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { useLayoutEffect, type PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { expect, it, onTestFinished } from "vitest";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { setUpStore } from "../../app/store";
import {
  applyChatEvent,
  bindSubmissionIncarnation,
} from "../../features/Chat/Thread/actions";
import { updateConfig } from "../../features/Config/configSlice";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { useChatReadingPosition } from "./useChatReadingPosition";

const bookmark = {
  trace: true,
  offset: -42,
  location: {
    rowKey: "row",
    memberKey: "member",
    messageIndex: -20,
    grouped: true,
  },
};
function pane(store: ReturnType<typeof setUpStore>, start = 100) {
  return renderHook(({ chatId }) => useChatReadingPosition(chatId, start), {
    initialProps: { chatId: "A" },
    wrapper: ({ children }: PropsWithChildren) => (
      <Provider store={store}>{children}</Provider>
    ),
  });
}
it("rebases absolute positions on a shifted live window and cancels a pending seek once", () => {
  const store = setUpStore();
  const first = pane(store);
  const open = new Map([["run", true]]);
  first.result.current.save(bookmark, open);
  first.unmount();
  open.clear();
  const { result, rerender } = pane(store, 110);
  expect(result.current.restoreIndex).toBe(80);
  expect(result.current.position?.location.messageIndex).toBe(-30);
  expect(result.current.position?.offset).toBe(-42);
  expect(result.current.open?.get("run")).toBe(true);
  act(() => result.current.finish());
  expect(result.current.restoreIndex).toBeUndefined();
  result.current.save({ trace: false, latest: true }, new Map());
  rerender({ chatId: "B" });
  rerender({ chatId: "A" });
  expect(result.current.position).toBeUndefined();
  expect(result.current.trace).toBe(false);
});

it.each(["store", "account", "workspace", "credential", "chat"])(
  "keeps bookmarks and disclosure state separate by %s",
  (scope) => {
    const store = setUpStore();
    const first = pane(store);
    first.result.current.save(bookmark, new Map([["run", true]]));
    first.unmount();
    const next = pane(scope === "store" ? setUpStore() : store);
    if (scope === "account") {
      onTestFinished(() => setEventBusAccount(null));
      act(() => setEventBusAccount({ id: "other", role: "user" }));
    } else if (scope === "workspace")
      act(() => {
        store.dispatch(updateConfig({ currentWorkspaceName: "other" }));
      });
    else if (scope === "credential")
      act(() => {
        store.dispatch(updateConfig({ apiKey: "synthetic-test-key" }));
      });
    else if (scope === "chat") next.rerender({ chatId: "B" });
    expect(next.result.current.trace).toBe(false);
    expect(next.result.current.position).toBeUndefined();
    expect(next.result.current.open).toBeUndefined();
    expect(next.result.current.sessionKey).not.toContain("synthetic-test-key");
    next.unmount();
  },
);

it("leaves the reader's own row unfolded on return, unless it was in a group", () => {
  const store = setUpStore();
  for (const grouped of [false, true]) {
    const reader = pane(store);
    act(() => reader.result.current.finish());
    reader.result.current.save(
      { ...bookmark, location: { ...bookmark.location, grouped } },
      new Map(),
      new Set(["near"]),
    );
    reader.unmount();
    const { result, unmount } = pane(store);
    expect(Array.from(result.current.held ?? [])).toEqual(
      grouped ? ["near"] : ["near", "member"],
    );
    unmount();
  }
});

it("shows the list again when the window moves twice before the reader is put back", () => {
  const store = setUpStore();
  let start = 100;
  const { result, rerender } = renderHook(
    () => {
      const reading = useChatReadingPosition("A", start, true);
      useLayoutEffect(() => {
        if (reading.leaving && start === 110) start = 120;
      });
      return reading;
    },
    {
      wrapper: ({ children }: PropsWithChildren) => (
        <Provider store={store}>{children}</Provider>
      ),
    },
  );
  start = 110;
  rerender();
  expect(start).toBe(120);
  expect(result.current.leaving).toBe(false);
});

it("returns only to a place saved as the window moved", () => {
  const store = setUpStore();
  let start = 100;
  let saves = false;
  const { result, rerender } = renderHook(
    () => {
      const reading = useChatReadingPosition("A", start, true);
      const { leaving, save } = reading;
      useLayoutEffect(
        () => () => {
          if (saves) save(bookmark, new Map());
        },
        [leaving, save],
      );
      return reading;
    },
    {
      wrapper: ({ children }: PropsWithChildren) => (
        <Provider store={store}>{children}</Provider>
      ),
    },
  );
  act(() => result.current.save(bookmark, new Map()));
  rerender();
  start = 110;
  rerender();
  expect(result.current.returning).toBe(false);
  expect(result.current.position).toBeUndefined();

  saves = true;
  start = 120;
  rerender();
  expect(result.current.returning).toBe(true);
  expect(result.current.restoreIndex).toBe(90);
});

it("keeps the reader's place when the engine reopens the same chat", () => {
  const store = setUpStore();
  const open = (engine: string, incarnation: string, seq: string) => {
    store.dispatch(
      applyChatEvent({ ...chatSnapshot("A", seq), engine_instance_id: engine }),
    );
    store.dispatch(bindSubmissionIncarnation({ chatId: "A", incarnation }));
  };
  open("engine", "first", "0");
  const reader = pane(store);
  const key = reader.result.current.sessionKey;
  act(() => open("engine", "reloaded", "1"));
  expect(reader.result.current.sessionKey).toBe(key);
  reader.result.current.save(bookmark, new Map([["run", true]]));
  reader.unmount();
  act(() => open("restarted", "fresh", "2"));
  const next = pane(store);
  expect(next.result.current.sessionKey).toBe(key);
  expect(next.result.current.position?.offset).toBe(-42);
  expect(next.result.current.open?.get("run")).toBe(true);
});
