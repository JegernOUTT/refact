import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { expect, it, onTestFinished } from "vitest";
import { setUpStore } from "../../app/store";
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
