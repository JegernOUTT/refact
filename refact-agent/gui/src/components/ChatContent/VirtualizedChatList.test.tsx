import { fireEvent, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { act } from "react-dom/test-utils";
import { beforeEach, describe, expect, test, vi } from "vitest";
import { render } from "../../utils/test-utils";
import { VirtualizedChatList } from "./VirtualizedChatList";
import { ToolCard } from "./ToolCard/ToolCard";
import {
  captureScrollAnchor,
  restoreScrollAnchor,
} from "./useChatScrollAnchor";

type VirtuosoCall = {
  alignToBottom?: boolean;
  atBottomStateChange?: (atBottom: boolean) => void;
  totalListHeightChanged?: (height: number) => void;
  increaseViewportBy?: { top: number; bottom: number };
  defaultItemHeight?: number;
  minOverscanItemCount?: { top: number; bottom: number };
  overscan?: { main: number; reverse: number };
  heightEstimates?: number[];
  itemsRendered?: (items: unknown[]) => void;
  firstItemIndex?: number;
  initialTopMostItemIndex?: { index: number; align: string };
  rangeChanged?: (range: { startIndex: number; endIndex: number }) => void;
  startReached?: (index: number) => void;
  skipAnimationFrameInResizeObserver?: boolean;
};

type ResizeObserverMockInstance = {
  callback: ResizeObserverCallback;
  disconnect: ReturnType<typeof vi.fn>;
  observe: ReturnType<typeof vi.fn>;
  unobserve: ReturnType<typeof vi.fn>;
};

function getVirtuosoCalls(): VirtuosoCall[] {
  return (
    ((globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ as
      | VirtuosoCall[]
      | undefined) ?? []
  );
}

function expectFollowOnGrowth(call: VirtuosoCall | undefined, follow: boolean) {
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  const top = scroller.scrollTop;
  const height =
    Math.max(scroller.scrollHeight, top + scroller.clientHeight) + 500;
  Object.defineProperty(scroller, "scrollHeight", {
    configurable: true,
    value: height,
  });
  expect(call?.totalListHeightChanged).toBeDefined();
  act(() => call?.totalListHeightChanged?.(height));
  expect(scroller.scrollTop).toBe(follow ? height : top);
}

function setElementHeight(height: number) {
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({
    x: 0,
    y: 0,
    width: 1024,
    height,
    top: 0,
    right: 1024,
    bottom: height,
    left: 0,
    toJSON: () => ({}),
  });
}

type Item = { key: string; text: string };

const items: Item[] = Array.from({ length: 4 }, (_, i) => ({
  key: `k-${i}`,
  text: `item-${i}`,
}));

function layoutRows() {
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  Object.defineProperties(scroller, {
    scrollTop: { configurable: true, value: 340, writable: true },
    clientHeight: { configurable: true, value: 300 },
    scrollHeight: { configurable: true, value: 2200, writable: true },
  });
  scroller.getBoundingClientRect = () => new DOMRect(0, 60, 320, 300);
  let growth = 0;
  const rows = screen.getAllByTestId("chat-virtuoso-item");
  rows.forEach((row, index) => {
    row.getBoundingClientRect = () =>
      new DOMRect(
        0,
        60 + index * 300 + (index > 0 ? growth : 0) - scroller.scrollTop,
        320,
        300 + (index === 0 ? growth : 0),
      );
  });
  const resize = (height: number) => {
    growth = height;
    Object.defineProperty(scroller, "scrollHeight", { value: 2200 + height });
    act(
      () =>
        getVirtuosoCalls()
          .at(-1)
          ?.totalListHeightChanged?.(2200 + height),
    );
  };
  return { scroller, rows, resize };
}

describe("VirtualizedChatList", () => {
  beforeEach(() => {
    (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ = [];
    vi.restoreAllMocks();
    setElementHeight(768);
    vi.useRealTimers();
  });

  test("holds the reading row across late history resizes without double compensating Virtuoso", () => {
    vi.useFakeTimers();
    render(
      <VirtualizedChatList
        items={items}
        isStreaming
        renderItem={(item) => item.text}
      />,
    );
    const { scroller, rows, resize } = layoutRows();
    fireEvent.wheel(scroller, { deltaY: -20 });
    scroller.scrollTop -= 20;
    fireEvent.scroll(scroller);
    const top = rows[1].getBoundingClientRect().top;
    act(() => {
      vi.advanceTimersByTime(2400);
    });
    resize(180);
    expect(rows[1].getBoundingClientRect().top).toBe(top);
    scroller.scrollTop += 40;
    resize(220);
    expect(rows[1].getBoundingClientRect().top).toBe(top);
    resize(80);
    expect(rows[1].getBoundingClientRect().top).toBe(top);
    act(() => getVirtuosoCalls().at(-1)?.atBottomStateChange?.(true));
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });

  test("a late nested result above the reader in a single expanded group keeps the visible member still", () => {
    render(
      <VirtualizedChatList
        items={items}
        renderItem={(item) => <div data-member-key={item.key}>{item.text}</div>}
      />,
    );
    const { scroller, rows } = layoutRows();
    const member = screen.getByText("item-1");
    let growth = 0;
    member.getBoundingClientRect = () =>
      new DOMRect(
        0,
        rows[1].getBoundingClientRect().top + 70 + growth,
        320,
        50,
      );
    fireEvent.keyDown(scroller, { key: "PageUp" });
    fireEvent.scroll(scroller);
    const top = member.getBoundingClientRect().top;
    growth = 140;
    act(() => getVirtuosoCalls().at(-1)?.totalListHeightChanged?.(2340));
    expect(member.getBoundingClientRect().top).toBe(top);
  });

  test("ignores a recycled DOM row and restores the captured key after remount", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller, rows } = layoutRows();
    const snapshot = captureScrollAnchor(scroller);
    if (!snapshot) throw new Error("expected a reading anchor");
    expect(snapshot.key).toBe("k-1");
    rows[1].dataset.chatScrollAnchorKey = "different";
    expect(restoreScrollAnchor(scroller, snapshot)).toBe(false);
    rows[2].dataset.chatScrollAnchorKey = "k-1";
    expect(restoreScrollAnchor(scroller, snapshot)).toBe(true);
    expect(scroller.scrollTop).toBe(640);
  });

  test("Back waits for an evicted archive placeholder to hydrate before revealing its member", async () => {
    const ready = vi.fn();
    const list = (loaded: boolean, jump = false) => (
      <VirtualizedChatList
        items={items}
        jump={jump ? { index: 1, nonce: 1, onReady: ready } : undefined}
        renderItem={(item) =>
          item.key === "k-1" && !loaded ? (
            <div data-history-placeholder="" />
          ) : (
            <div data-member-key={item.key}>{item.text}</div>
          )
        }
      />
    );
    const { rerender } = render(list(false));
    const { rows, scroller } = layoutRows();
    rerender(list(false, true));
    Object.defineProperty(scroller, "scrollHeight", { value: 300 });
    act(() => getVirtuosoCalls().at(-1)?.totalListHeightChanged?.(300));
    expect(screen.getByTitle("Follow stream")).toBeVisible();
    expect(ready).not.toHaveBeenCalled();
    Object.defineProperty(scroller, "scrollHeight", { value: 2200 });
    rerender(list(true, true));
    await waitFor(() => expect(ready).toHaveBeenCalledWith(rows[1]));
    expect(ready).toHaveBeenCalledOnce();
  });

  test("resumes only a pending archive jump when its pane reappears", async () => {
    const observers: ResizeObserverCallback[] = [];
    const previous = globalThis.ResizeObserver;
    vi.stubGlobal(
      "ResizeObserver",
      vi.fn((callback: ResizeObserverCallback) => {
        observers.push(callback);
        return { observe: vi.fn(), unobserve: vi.fn(), disconnect: vi.fn() };
      }),
    );
    const resize = (height: number) => {
      setElementHeight(height);
      act(() => observers[0]([], {} as ResizeObserver));
    };
    try {
      const ready = vi.fn();
      const list = (loaded: boolean) => (
        <VirtualizedChatList
          items={items}
          jump={{ index: 1, nonce: 1, onReady: ready }}
          renderItem={(item) =>
            !loaded ? <div data-history-placeholder="" /> : item.text
          }
        />
      );
      const { rerender } = render(list(false));
      const first = screen.getByTestId("chat-virtuoso-scroller");
      resize(0);
      expect(first.isConnected).toBe(true);
      rerender(list(true));
      expect(ready).not.toHaveBeenCalled();
      resize(480);
      const { rows } = layoutRows();
      await waitFor(() => expect(ready).toHaveBeenCalledWith(rows[1]));
      resize(0);
      resize(480);
      expect(ready).toHaveBeenCalledOnce();
    } finally {
      vi.stubGlobal("ResizeObserver", previous);
    }
  });

  test("Follow cancels a delayed inner reveal even after the parent has consumed the jump", () => {
    const cancel = vi.fn();
    const list = (jump: boolean) => (
      <VirtualizedChatList
        items={items}
        renderItem={(item) => item.text}
        jump={jump ? { index: 1, nonce: 1, onReady: () => cancel } : undefined}
      />
    );
    const { rerender } = render(list(false));
    const { scroller } = layoutRows();
    scroller.scrollTo = vi.fn();
    rerender(list(true));
    rerender(list(false));
    expect(cancel).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTitle("Follow stream"));
    expect(cancel).toHaveBeenCalledOnce();
  });

  test("waits for a visible, measured jump row and abandons stale and superseded requests", async () => {
    const ready = vi.fn();
    const list = (index = -1, nonce = 1) => (
      <VirtualizedChatList
        items={items}
        renderItem={(item) => item.text}
        jump={{ index, nonce, onReady: ready }}
      />
    );
    const { rerender } = render(list());
    const { scroller, rows } = layoutRows();
    expect(ready).not.toHaveBeenCalled();
    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    rows[2].style.visibility = "hidden";
    rows[1].dataset.knownSize = "32";
    Object.defineProperty(rows[1], "offsetHeight", { value: 300 });
    rerender(list(2, 2));
    expect(ready).not.toHaveBeenCalled();
    rerender(list(1, 3));
    rows[2].style.visibility = "visible";
    expect(ready).not.toHaveBeenCalled();
    rows[1].dataset.knownSize = "300";
    await waitFor(() => expect(ready).toHaveBeenCalledWith(rows[1]));
    expect(ready).toHaveBeenCalledOnce();
    expect(scroller.scrollTop).toBe(300);
    rows[2].style.visibility = "hidden";
    rerender(list(2, 4));
    fireEvent.wheel(scroller, { deltaY: -60 });
    rows[2].style.visibility = "visible";
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(ready).toHaveBeenCalledOnce();
  });

  test("jumps by relative index once, keeps a delayed nested target still, and releases it for latest", async () => {
    const ready = vi.fn();
    const list = (nonce?: number, latest = false) => (
      <VirtualizedChatList
        firstItemIndex={100}
        items={items}
        isStreaming
        renderItem={(item) => <div>{item.text}</div>}
        jump={
          nonce === undefined
            ? undefined
            : { index: 2, nonce, latest, offset: -10, onReady: ready }
        }
      />
    );
    const { rerender } = render(list());
    const { scroller, rows, resize } = layoutRows();
    rerender(list(1));
    await waitFor(() => expect(ready).toHaveBeenCalledWith(rows[2]));
    expect(scroller.scrollTop).toBe(610);
    rerender(list(1));
    expect(ready).toHaveBeenCalledOnce();
    const target = screen.getByText("item-2");
    let growth = 100;
    target.getBoundingClientRect = () =>
      new DOMRect(0, rows[2].getBoundingClientRect().top + growth, 320, 36);
    target.dataset.trajectoryTarget = "0";
    scroller.scrollTop = 700;
    fireEvent.scroll(scroller);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    growth += 50;
    resize(120);
    expect(target.getBoundingClientRect().top).toBe(60);
    act(() => getVirtuosoCalls().at(-1)?.atBottomStateChange?.(true));
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
    rerender(list(2, true));
    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    resize(200);
    expect(scroller.scrollTop).toBe(scroller.scrollHeight);
  });

  test.each(["PageDown", "touch", "scrollbar"])(
    "%s takes over from an expanding trigger",
    (input) => {
      vi.useFakeTimers();
      render(
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => (
            <ToolCard
              icon={null}
              summary={item.text}
              status="success"
              isOpen={false}
              onToggle={() => undefined}
            />
          )}
        />,
      );
      const { scroller, rows } = layoutRows();
      const trigger = screen.getByRole("button", { name: /item-1/ });
      trigger.getBoundingClientRect = () => rows[1].getBoundingClientRect();
      fireEvent.click(trigger);
      if (input === "touch") fireEvent.touchStart(scroller);
      else if (input === "scrollbar") fireEvent.pointerDown(scroller);
      else fireEvent.keyDown(scroller, { key: input });
      scroller.scrollTop += 100;
      fireEvent.scroll(scroller);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(scroller.scrollTop).toBe(440);
      expect(screen.getByTitle("Follow stream")).toBeVisible();
    },
  );

  test.each([{ ctrlKey: true }, { shiftKey: true }])(
    "modified wheel (%j) and keyboard activation do not break following",
    (modifier) => {
      render(
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <button>{item.text}</button>}
        />,
      );
      const { scroller } = layoutRows();
      // happy-dom's WheelEvent constructor drops modifier keys.
      const wheel = new WheelEvent("wheel", { bubbles: true, deltaY: -40 });
      fireEvent(scroller, Object.assign(wheel, modifier));
      fireEvent.keyDown(screen.getByText("item-1"), {
        key: " ",
        shiftKey: true,
      });
      expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    },
  );

  test("reports absolute history ranges while initializing at a relative row index", () => {
    const onRangeChanged = vi.fn();
    const onStartReached = vi.fn();
    const { rerender } = render(
      <VirtualizedChatList
        items={items}
        renderItem={(item) => item.text}
        firstItemIndex={100}
        initialScrollIndex={3}
        onRangeChanged={onRangeChanged}
        onStartReached={onStartReached}
      />,
    );
    expect(getVirtuosoCalls().at(-1)).toMatchObject({
      firstItemIndex: 100,
      initialTopMostItemIndex: { index: 3, align: "end" },
    });
    rerender(
      <VirtualizedChatList
        items={[{ key: "old", text: "older" }, ...items]}
        renderItem={(item) => item.text}
        firstItemIndex={99}
        initialScrollIndex={4}
        onRangeChanged={onRangeChanged}
        onStartReached={onStartReached}
      />,
    );
    const props = getVirtuosoCalls().at(-1);
    expect(props).toMatchObject({ firstItemIndex: 99 });
    const range = { startIndex: 100, endIndex: 103 };
    props?.rangeChanged?.(range);
    props?.startReached?.(99);
    expect(onRangeChanged).toHaveBeenCalledWith(range);
    expect(onStartReached).toHaveBeenCalledOnce();
  });

  test("bottom-aligns only on request, not for every windowed history", () => {
    const list = (alignToBottom?: boolean) => (
      <VirtualizedChatList
        items={items}
        renderItem={(item) => item.text}
        hasOlderHistory
        alignToBottom={alignToBottom}
      />
    );
    const { rerender } = render(list(true));
    expect(getVirtuosoCalls().at(-1)?.alignToBottom).toBe(true);
    rerender(list(false));
    expect(getVirtuosoCalls().at(-1)?.alignToBottom).toBe(false);
    rerender(list());
    expect(getVirtuosoCalls().at(-1)?.alignToBottom).toBe(false);
  });

  test("updates header and footer content without losing local state", async () => {
    function Slot({ label }: { label: string }) {
      const [count, setCount] = useState(0);
      return (
        <button onClick={() => setCount(count + 1)}>
          {label}: {count}
        </button>
      );
    }
    const list = (label: string) => (
      <VirtualizedChatList
        items={items}
        renderItem={(item) => <div>{item.text}</div>}
        header={<Slot label={`Header ${label}`} />}
        footer={<Slot label={`Footer ${label}`} />}
      />
    );
    const view = render(list("before"));
    const header = screen.getByRole("button", { name: "Header before: 0" });
    const footer = screen.getByRole("button", { name: "Footer before: 0" });
    await view.user.click(header);
    await view.user.click(footer);
    view.rerender(list("after"));
    expect(screen.getByRole("button", { name: "Header after: 1" })).toBe(
      header,
    );
    expect(screen.getByRole("button", { name: "Footer after: 1" })).toBe(
      footer,
    );
  });

  test("passes per-item height estimates cached by item key", () => {
    const estimate = vi.fn((item: Item) => 40 + item.text.length);
    const { rerender } = render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          renderItem={(item) => <div>{item.text}</div>}
          estimateItemHeight={estimate}
        />
      </div>,
    );

    expect(getVirtuosoCalls().at(-1)?.heightEstimates).toEqual(
      items.map((item) => 40 + item.text.length),
    );
    expect(estimate).toHaveBeenCalledTimes(items.length);

    const appended = [...items, { key: "k-new", text: "fresh" }];
    rerender(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={appended}
          renderItem={(item) => <div>{item.text}</div>}
          estimateItemHeight={estimate}
        />
      </div>,
    );

    expect(getVirtuosoCalls().at(-1)?.heightEstimates).toEqual(
      appended.map((item) => 40 + item.text.length),
    );
    expect(estimate).toHaveBeenCalledTimes(items.length + 1);
  });

  test("covers the list with a loading overlay until items are rendered", async () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    await waitFor(() =>
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument(),
    );
  });

  test("keeps a returning transcript covered until its measured row reaches the saved pixel", async () => {
    const ready = vi.fn();
    const defer = globalThis as Record<string, unknown>;
    defer.__VIRTUOSO_DEFER_PAINT__ = true;
    function ReturningList({ loaded }: { loaded: boolean }) {
      const [restoring, setRestoring] = useState(true);
      const finish = () => setRestoring(false);
      return (
        <VirtualizedChatList
          items={items}
          renderItem={(item) =>
            item.key === "k-1" && !loaded ? (
              <div data-history-placeholder="" />
            ) : (
              item.text
            )
          }
          jump={
            restoring
              ? {
                  restoring: true,
                  index: 1,
                  nonce: 0,
                  offset: -198,
                  onCancel: finish,
                  onReady: (row) => {
                    ready(row.getBoundingClientRect().top);
                    finish();
                    return undefined;
                  },
                }
              : undefined
          }
        />
      );
    }
    try {
      const { rerender } = render(<ReturningList loaded={false} />);
      const { scroller, rows } = layoutRows();
      scroller.scrollTop = 275;
      const target = rows[1];
      target.dataset.knownSize = "120";
      Object.defineProperty(target, "offsetHeight", { value: 300 });
      rerender(<ReturningList loaded />);
      act(
        () =>
          getVirtuosoCalls()
            .at(-1)
            ?.itemsRendered?.([{ index: 1 }]),
      );
      expect(getVirtuosoCalls().at(-1)?.itemsRendered).toBeUndefined();
      await act(async () => {
        await Promise.resolve();
      });
      const top = scroller.getBoundingClientRect().top;
      expect(target.getBoundingClientRect().top - top).toBe(25);
      expect(ready).not.toHaveBeenCalled();
      expect(screen.getByTestId("chat-loading")).toBeInTheDocument();
      target.dataset.knownSize = "300";
      await waitFor(() =>
        expect(ready).toHaveBeenCalledExactlyOnceWith(top - 198),
      );
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
      expect(target.getBoundingClientRect().top - top).toBe(-198);
    } finally {
      delete defer.__VIRTUOSO_DEFER_PAINT__;
    }
  });

  test.each(["wheel", "touch"])(
    "%s on the overlay cancels an outstanding bookmark",
    async (gesture) => {
      const ready = vi.fn();
      const cancelled = vi.fn();
      function ReturningList() {
        const [pending, setPending] = useState(true);
        return (
          <VirtualizedChatList
            items={items}
            renderItem={() => <div data-history-placeholder="" />}
            jump={
              pending
                ? {
                    restoring: true,
                    index: 1,
                    nonce: 0,
                    offset: -198,
                    onReady: ready,
                    onCancel: () => {
                      cancelled();
                      setPending(false);
                    },
                  }
                : undefined
            }
          />
        );
      }
      render(<ReturningList />);
      const { rows, scroller } = layoutRows();
      const overlay = screen.getByTestId("chat-loading");
      for (const modifier of [{ ctrlKey: true }, { shiftKey: true }]) {
        const wheel = new WheelEvent("wheel", { bubbles: true, deltaY: -60 });
        fireEvent(overlay, Object.assign(wheel, modifier));
      }
      fireEvent.wheel(overlay, { deltaX: 10 });
      expect(cancelled).not.toHaveBeenCalled();
      if (gesture === "wheel") fireEvent.wheel(overlay, { deltaY: -60 });
      else fireEvent.touchMove(overlay);
      expect(cancelled).toHaveBeenCalledOnce();
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
      await act(async () => {
        rows[1].querySelector("[data-history-placeholder]")?.remove();
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
      expect(ready).not.toHaveBeenCalled();
      expect(scroller.scrollTop).toBe(340);
    },
  );

  test("a stuck bookmark cannot extend the initial overlay deadline as the stream grows", () => {
    vi.useFakeTimers();
    const defer = globalThis as Record<string, unknown>;
    defer.__VIRTUOSO_DEFER_PAINT__ = true;
    try {
      const list = (data: Item[]) => (
        <VirtualizedChatList
          items={data}
          renderItem={() => <div data-history-placeholder="" />}
          jump={{ restoring: true, index: 1, nonce: 0 }}
        />
      );
      const { rerender } = render(list(items));
      act(() => {
        vi.advanceTimersByTime(2000);
      });
      act(
        () =>
          getVirtuosoCalls()
            .at(-1)
            ?.itemsRendered?.([{ index: 1 }]),
      );
      rerender(list([...items, { key: "later", text: "later" }]));
      act(() => {
        vi.advanceTimersByTime(999);
      });
      expect(screen.getByTestId("chat-loading")).toBeInTheDocument();
      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    } finally {
      delete defer.__VIRTUOSO_DEFER_PAINT__;
      vi.useRealTimers();
    }
  });

  test("keeps the loading overlay until Virtuoso paints, with a timeout fallback", () => {
    vi.useFakeTimers();
    (globalThis as Record<string, unknown>).__VIRTUOSO_DEFER_PAINT__ = true;
    try {
      render(
        <div style={{ height: 400 }}>
          <VirtualizedChatList
            items={items}
            renderItem={(item) => <div>{item.text}</div>}
          />
        </div>,
      );

      expect(screen.getByTestId("chat-loading")).toHaveAttribute(
        "aria-busy",
        "true",
      );
      act(() => {
        vi.advanceTimersByTime(2999);
      });
      expect(screen.getByTestId("chat-loading")).toBeInTheDocument();
      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    } finally {
      delete (globalThis as Record<string, unknown>).__VIRTUOSO_DEFER_PAINT__;
      vi.useRealTimers();
    }
  });

  test("hides the loading overlay as soon as Virtuoso reports rendered items", () => {
    (globalThis as Record<string, unknown>).__VIRTUOSO_DEFER_PAINT__ = true;
    try {
      render(
        <div style={{ height: 400 }}>
          <VirtualizedChatList
            items={items}
            renderItem={(item) => <div>{item.text}</div>}
          />
        </div>,
      );
      expect(screen.getByTestId("chat-loading")).toBeInTheDocument();

      act(() => {
        getVirtuosoCalls()
          .at(-1)
          ?.itemsRendered?.([{ index: 0 }]);
      });
      expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    } finally {
      delete (globalThis as Record<string, unknown>).__VIRTUOSO_DEFER_PAINT__;
    }
  });

  test("waits for a non-zero wrapper height before mounting Virtuoso", () => {
    setElementHeight(0);
    const previousResizeObserver = globalThis.ResizeObserver;
    const resizeObservers: ResizeObserverMockInstance[] = [];
    const ResizeObserverMock = vi.fn((callback: ResizeObserverCallback) => {
      const instance: ResizeObserverMockInstance = {
        callback,
        disconnect: vi.fn(),
        observe: vi.fn(),
        unobserve: vi.fn(),
      };
      resizeObservers.push(instance);
      return instance;
    });
    vi.stubGlobal("ResizeObserver", ResizeObserverMock);

    const { unmount } = render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    expect(
      screen.getByTestId("chat-virtualized-list-wrapper"),
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId("chat-virtuoso-scroller"),
    ).not.toBeInTheDocument();

    setElementHeight(400);
    const observer = resizeObservers[0];
    act(() => {
      observer.callback([], {} as ResizeObserver);
    });

    expect(screen.getByTestId("chat-virtuoso-scroller")).toBeInTheDocument();
    unmount();
    expect(resizeObservers[0]?.disconnect).toHaveBeenCalled();
    vi.stubGlobal("ResizeObserver", previousResizeObserver);
  });

  test("keeps empty-rendering rows measurable", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={() => null}
        />
      </div>,
    );

    expect(screen.getAllByTestId("chat-virtuoso-item")).toHaveLength(
      items.length,
    );
  });

  test("re-arms auto-follow when keyboard users scroll back down", async () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);

    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });
    fireEvent.scroll(scroller);

    fireEvent.wheel(scroller, { deltaY: -20 });
    scroller.scrollTop = 40;
    fireEvent.scroll(scroller);
    const onBottom = call?.atBottomStateChange;
    expect(onBottom).toBeDefined();
    onBottom?.(false);
    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();

    fireEvent.keyDown(scroller, { key: "End" });
    onBottom?.(true);
    await waitFor(() => {
      expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    });
  });

  test("re-pins to the bottom on total height change while following", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);
    Object.defineProperty(scroller, "scrollHeight", {
      configurable: true,
      value: 2000,
    });
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 500,
      writable: true,
    });

    call?.totalListHeightChanged?.(2000);
    expect(scroller.scrollTop).toBe(2000);
  });

  test("does not re-pin on total height change after the user scrolled up", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);
    Object.defineProperty(scroller, "scrollHeight", {
      configurable: true,
      value: 2000,
    });
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 500,
      writable: true,
    });

    fireEvent.wheel(scroller, { deltaY: -20 });
    call?.totalListHeightChanged?.(2000);
    expect(scroller.scrollTop).toBe(500);
  });

  test("re-arms auto-follow when bottom is reached without a tracked gesture", async () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);

    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });
    fireEvent.scroll(scroller);

    fireEvent.wheel(scroller, { deltaY: -20 });
    scroller.scrollTop = 40;
    fireEvent.scroll(scroller);
    const onBottom = call?.atBottomStateChange;
    expect(onBottom).toBeDefined();
    onBottom?.(false);
    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();

    // Simulate a scrollbar drag landing at the bottom: no wheel/keyboard
    // events are emitted, the intent window from the wheel-up has passed,
    // and no suppression window is active.
    await new Promise((resolve) => setTimeout(resolve, 510));
    onBottom?.(true);
    await waitFor(() => {
      expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    });
    expectFollowOnGrowth(call, true);
  });

  test("does not treat Virtuoso passive upward corrections as user scroll", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });

    fireEvent.scroll(scroller);
    scroller.scrollTop = 40;
    fireEvent.scroll(scroller);

    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
  });

  test("shows the follow button when an idle chat scrolls away from bottom", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming={false}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    Object.defineProperties(scroller, {
      scrollTop: { configurable: true, value: 1600, writable: true },
      clientHeight: { configurable: true, value: 400 },
      scrollHeight: { configurable: true, value: 2000 },
    });
    fireEvent.scroll(scroller);

    scroller.scrollTop = 800;
    fireEvent.scroll(scroller);
    getVirtuosoCalls().at(-1)?.atBottomStateChange?.(false);

    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();

    scroller.scrollTop = 1600;
    fireEvent.scroll(scroller);

    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
  });

  test("keeps following when dynamic height temporarily reports not at bottom", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const call = getVirtuosoCalls().at(-1);
    act(() => call?.atBottomStateChange?.(false));
    expectFollowOnGrowth(call, true);
  });

  test("reversing the same scrollbar drag after reaching the bottom holds the reader", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller } = layoutRows();
    fireEvent.wheel(scroller, { deltaY: -30 });
    fireEvent.pointerDown(scroller);
    scroller.scrollTop = 1900;
    fireEvent.scroll(scroller);
    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    scroller.scrollTop = 1350;
    fireEvent.scroll(scroller);
    fireEvent.pointerUp(scroller);
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
  });

  test("real pointer scroll-up disables follow even during suppression window", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });

    fireEvent.scroll(scroller);
    expectFollowOnGrowth(call, true);
    fireEvent.pointerDown(scroller);
    scroller.scrollTop = 40;
    fireEvent.scroll(scroller);

    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();
    expectFollowOnGrowth(call, false);
  });

  test("pins the final post-stream row, not a recreation of the same output", () => {
    const list = (data: Item[], streaming = false) => (
      <VirtualizedChatList
        items={data}
        isStreaming={streaming}
        renderItem={(item) => item.text}
      />
    );
    const { rerender } = render(list(items, true));
    const { scroller } = layoutRows();
    const done = [...items, { key: "done", text: "task done" }];
    rerender(list(done));
    expect(scroller.scrollTop).toBe(scroller.scrollHeight);
    scroller.scrollTop = 150;
    rerender(list([...done]));
    expect(scroller.scrollTop).toBe(150);
  });

  test.each(["wheel", "PageUp", "touch"])(
    "%s cannot detach an already-following short transcript",
    (input) => {
      render(
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => item.text}
        />,
      );
      const { scroller } = layoutRows();
      Object.defineProperty(scroller, "scrollHeight", { value: 300 });
      scroller.scrollTop = 0;
      if (input === "wheel") fireEvent.wheel(scroller, { deltaY: -20 });
      else if (input === "PageUp") fireEvent.keyDown(scroller, { key: input });
      else {
        fireEvent.touchStart(scroller);
        fireEvent.touchMove(scroller);
        fireEvent.touchEnd(scroller);
      }
      expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
      expectFollowOnGrowth(getVirtuosoCalls().at(-1), true);
    },
  );

  test("a collapse that removes the scroll range releases an explicit hold", () => {
    const list = (jump?: { index: number; nonce: number }) => (
      <VirtualizedChatList
        items={items}
        jump={jump}
        isStreaming
        renderItem={(item) => item.text}
      />
    );
    const { rerender } = render(list());
    const { scroller } = layoutRows();
    rerender(list({ index: 1, nonce: 1 }));
    expect(screen.getByTitle("Follow stream")).toBeVisible();
    Object.defineProperty(scroller, "scrollHeight", { value: 300 });
    act(() => getVirtuosoCalls().at(-1)?.totalListHeightChanged?.(300));
    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), true);
  });

  test("a resize before the native scroll event compensates only the load above the reader", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller, rows, resize } = layoutRows();
    fireEvent.scroll(scroller);
    const top = () => rows[1].getBoundingClientRect().top;
    const before = top();
    fireEvent.wheel(scroller, { deltaY: -30 });
    scroller.scrollTop -= 30;
    resize(100);
    expect(top()).toBe(before + 30);
    fireEvent.scroll(scroller);
    fireEvent.wheel(scroller, { deltaY: 100 });
    scroller.scrollTop += 100;
    resize(180);
    expect(top()).toBe(before - 70);
    fireEvent.scroll(scroller);
    resize(240);
    expect(top()).toBe(before - 70);
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });

  test("does not count an already applied wheel delta twice toward the bottom", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller } = layoutRows();
    fireEvent.wheel(scroller, { deltaY: -500 });
    scroller.scrollTop = 1400;
    fireEvent.scroll(scroller);
    // The compositor can move scrollTop before the passive wheel listener.
    scroller.scrollTop += 300;
    fireEvent.wheel(scroller, { deltaY: 300 });
    fireEvent.scroll(scroller);
    expect(screen.getByTitle("Follow stream")).toBeVisible();
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
  });

  test("leaves the last downward wheel to the compositor instead of racing its scroll", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller } = layoutRows();
    fireEvent.scroll(scroller);
    fireEvent.wheel(scroller, { deltaY: -300 });
    scroller.scrollTop -= 300;
    fireEvent.scroll(scroller);
    const top = scroller.scrollTop;
    fireEvent.wheel(scroller, { deltaY: 2000 });
    expect(scroller.scrollTop).toBe(top);
    scroller.scrollTop = 1900;
    fireEvent.scroll(scroller);
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), true);
  });

  test("a passive wheel across virtual windows anchors the newly mounted rows", () => {
    render(
      <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
    );
    const { scroller, rows, resize } = layoutRows();
    scroller.scrollTop = 1900;
    fireEvent.scroll(scroller);
    // The old range is offscreen until Virtuoso receives the scroll event.
    const bounds = rows.map((row) =>
      vi.spyOn(row, "getBoundingClientRect").mockReturnValue(new DOMRect()),
    );
    scroller.scrollTop = 340;
    fireEvent.wheel(scroller, { deltaY: -1560 });
    for (const bound of bounds) bound.mockRestore();
    fireEvent.scroll(scroller);
    const before = rows[1].getBoundingClientRect().top;
    resize(100);
    expect(rows[1].getBoundingClientRect().top).toBe(before);
  });

  test.each(["pause", "reverse"])(
    "a %s ends the wheel burst before another partial gesture",
    (interrupt) => {
      vi.useFakeTimers();
      render(
        <VirtualizedChatList items={items} renderItem={(item) => item.text} />,
      );
      const { scroller } = layoutRows();
      fireEvent.wheel(scroller, { deltaY: -500 });
      scroller.scrollTop = 1400;
      fireEvent.scroll(scroller);
      fireEvent.wheel(scroller, { deltaY: 300 });
      scroller.scrollTop += 300;
      fireEvent.scroll(scroller);
      expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
      if (interrupt === "pause") vi.advanceTimersByTime(600);
      else {
        fireEvent.wheel(scroller, { deltaY: -100 });
        scroller.scrollTop -= 100;
        fireEvent.scroll(scroller);
      }
      fireEvent.wheel(scroller, { deltaY: 300 });
      expectFollowOnGrowth(getVirtuosoCalls().at(-1), false);
    },
  );

  test("a downward wheel that reaches the old edge pins the next stream resize, not a partial wheel", () => {
    render(
      <VirtualizedChatList
        items={items}
        isStreaming
        renderItem={(item) => item.text}
      />,
    );
    const { scroller } = layoutRows();
    fireEvent.wheel(scroller, { deltaY: -30 });
    fireEvent.wheel(scroller, { deltaY: 30, deltaMode: 0 });
    expect(screen.getByTitle("Follow stream")).toBeVisible();
    fireEvent.wheel(scroller, { deltaY: 2000, deltaMode: 0 });
    expectFollowOnGrowth(getVirtuosoCalls().at(-1), true);
    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
  });

  test("wheel scroll-up disables follow before Virtuoso emits scroll", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const call = getVirtuosoCalls().at(-1);

    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });
    fireEvent.scroll(scroller);

    fireEvent.wheel(scroller, { deltaY: -30 });

    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();
    expectFollowOnGrowth(call, false);
  });

  test("wheel inside nested scrollable content does not disable outer auto-follow", () => {
    render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming
          renderItem={(item) => (
            <div
              data-testid={`nested-${item.key}`}
              style={{ overflowY: "auto", maxHeight: 20 }}
            >
              <div style={{ height: 80 }}>{item.text}</div>
            </div>
          )}
        />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    const nested = screen.getByTestId("nested-k-1");
    const call = getVirtuosoCalls().at(-1);

    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 100,
      writable: true,
    });
    Object.defineProperties(nested, {
      scrollTop: { configurable: true, value: 10, writable: true },
      scrollHeight: { configurable: true, value: 80 },
      clientHeight: { configurable: true, value: 20 },
    });
    fireEvent.scroll(scroller);

    fireEvent.wheel(nested, { deltaY: -30 });

    expect(screen.queryByTitle("Follow stream")).not.toBeInTheDocument();
    expectFollowOnGrowth(call, true);
  });

  test("restores captured anchor when content above grows", () => {
    const scroller = document.createElement("div");
    const anchor = document.createElement("div");
    scroller.append(anchor);

    Object.defineProperties(scroller, {
      scrollTop: { configurable: true, value: 120, writable: true },
      clientHeight: { configurable: true, value: 300 },
      scrollHeight: { configurable: true, value: 900 },
    });
    scroller.getBoundingClientRect = vi.fn(() => ({
      x: 0,
      y: 0,
      width: 320,
      height: 300,
      top: 0,
      right: 320,
      bottom: 300,
      left: 0,
      toJSON: () => ({}),
    }));
    anchor.dataset.chatScrollAnchorItem = "true";
    anchor.dataset.chatScrollAnchorKey = "anchor";
    anchor.getBoundingClientRect = vi
      .fn()
      .mockReturnValueOnce({
        x: 0,
        y: 40,
        width: 320,
        height: 40,
        top: 40,
        right: 320,
        bottom: 80,
        left: 0,
        toJSON: () => ({}),
      })
      .mockReturnValueOnce({
        x: 0,
        y: 104,
        width: 320,
        height: 40,
        top: 104,
        right: 320,
        bottom: 144,
        left: 0,
        toJSON: () => ({}),
      });

    const snapshot = captureScrollAnchor(scroller);
    expect(snapshot?.key).toBe("anchor");
    if (!snapshot) throw new Error("expected captured anchor");
    expect(restoreScrollAnchor(scroller, snapshot)).toBe(true);
    expect(scroller.scrollTop).toBe(184);
  });

  test("does not capture an anchor while at bottom", () => {
    const scroller = document.createElement("div");
    const anchor = document.createElement("div");
    scroller.append(anchor);
    Object.defineProperties(scroller, {
      scrollTop: { configurable: true, value: 576, writable: true },
      clientHeight: { configurable: true, value: 300 },
      scrollHeight: { configurable: true, value: 900 },
    });
    anchor.dataset.chatScrollAnchorItem = "true";

    expect(captureScrollAnchor(scroller)).toBeNull();
  });

  test.each([
    { input: "no wheel", target: null, deltaY: 0, expectedTop: 336 },
    {
      input: "transcript wheel up",
      target: "chat-virtuoso-scroller",
      deltaY: -166,
      expectedTop: 138,
    },
    {
      input: "transcript wheel down",
      target: "chat-virtuoso-scroller",
      deltaY: 166,
      expectedTop: 470,
    },
    {
      input: "nested wheel up",
      target: "nested-tool-output",
      deltaY: -16,
      expectedTop: 336,
    },
    {
      input: "horizontal wheel",
      target: "chat-virtuoso-scroller",
      deltaY: 0,
      expectedTop: 336,
    },
  ])(
    "anchors ToolCard expansion appropriately with $input",
    ({ target, deltaY, expectedTop }) => {
      vi.useFakeTimers();

      const initialScrollTop = 240;
      let expansionHeight = 0;

      function ExpandableToolList() {
        const [open, setOpen] = useState(false);
        return (
          <VirtualizedChatList
            items={items}
            renderItem={(item) => {
              if (item.key === "k-0") {
                return (
                  <ToolCard
                    icon={null}
                    summary="Expandable tool"
                    status="success"
                    isOpen={open}
                    onToggle={() => {
                      expansionHeight = 64;
                      setOpen(true);
                    }}
                  >
                    <div style={{ height: 64 }}>Expanded</div>
                  </ToolCard>
                );
              }
              if (item.key === "k-1") {
                return (
                  <div
                    data-testid="nested-tool-output"
                    style={{ overflowY: "auto" }}
                  >
                    <span>{item.text}</span>
                  </div>
                );
              }
              return <div>{item.text}</div>;
            }}
          />
        );
      }

      render(
        <div style={{ height: 400 }}>
          <ExpandableToolList />
        </div>,
      );

      const scroller = screen.getByTestId("chat-virtuoso-scroller");
      const nested = screen.getByTestId("nested-tool-output");
      Object.defineProperties(nested, {
        scrollTop: { configurable: true, value: 40, writable: true },
        scrollHeight: { configurable: true, value: 80 },
        clientHeight: { configurable: true, value: 20 },
      });
      Object.defineProperties(scroller, {
        scrollTop: {
          configurable: true,
          value: initialScrollTop,
          writable: true,
        },
        clientHeight: { configurable: true, value: 300 },
        scrollHeight: { configurable: true, value: 900 },
      });
      scroller.getBoundingClientRect = vi.fn(() => ({
        x: 0,
        y: 0,
        width: 320,
        height: 300,
        top: 0,
        right: 320,
        bottom: 300,
        left: 0,
        toJSON: () => ({}),
      }));

      const rows = screen.getAllByTestId("chat-virtuoso-item");
      rows.forEach((row, index) => {
        row.getBoundingClientRect = vi.fn(() => {
          if (index === 0) {
            return {
              x: 0,
              y: -140,
              width: 320,
              height: 80,
              top: -140,
              right: 320,
              bottom: -60,
              left: 0,
              toJSON: () => ({}),
            };
          }
          const top =
            40 +
            (index - 1) * 80 +
            expansionHeight -
            (scroller.scrollTop - initialScrollTop);
          return {
            x: 0,
            y: top,
            width: 320,
            height: 80,
            top,
            right: 320,
            bottom: top + 80,
            left: 0,
            toJSON: () => ({}),
          };
        });
      });

      fireEvent.click(screen.getByRole("button", { name: /expandable tool/i }));
      act(() => {
        vi.advanceTimersToNextFrame();
      });
      expect(scroller.scrollTop).toBe(304);

      expansionHeight += 32;
      if (target) {
        const wheelTarget = screen.getByTestId(target);
        expect(
          fireEvent.wheel(wheelTarget, {
            deltaX: deltaY === 0 ? 40 : 0,
            deltaY,
          }),
        ).toBe(true);
        // Apply the browser's default movement before the next paint or scroll event.
        wheelTarget.scrollTop += deltaY;
      }
      act(() => {
        vi.advanceTimersToNextFrame();
      });
      expect(scroller.scrollTop).toBe(expectedTop);
    },
  );

  test("prepared ToolCard anchor expires before later toggles", () => {
    vi.useFakeTimers();
    const animationFrames: FrameRequestCallback[] = [];
    vi.stubGlobal(
      "requestAnimationFrame",
      vi.fn((callback: FrameRequestCallback) => {
        animationFrames.push(callback);
        return animationFrames.length;
      }),
    );
    vi.stubGlobal("cancelAnimationFrame", vi.fn());

    let expanded = false;

    function ExpandableToolList() {
      const [open, setOpen] = useState(false);
      return (
        <VirtualizedChatList
          items={items}
          renderItem={(item) => {
            if (item.key === "k-0") {
              return (
                <ToolCard
                  icon={null}
                  summary="Expiring anchor tool"
                  status="success"
                  isOpen={open}
                  onToggle={() => {
                    expanded = !expanded;
                    setOpen((current) => !current);
                  }}
                >
                  <div style={{ height: 64 }}>Expanded</div>
                </ToolCard>
              );
            }
            return <div>{item.text}</div>;
          }}
        />
      );
    }

    render(
      <div style={{ height: 400 }}>
        <ExpandableToolList />
      </div>,
    );

    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    Object.defineProperties(scroller, {
      scrollTop: { configurable: true, value: 120, writable: true },
      clientHeight: { configurable: true, value: 300 },
      scrollHeight: { configurable: true, value: 900 },
    });
    scroller.getBoundingClientRect = vi.fn(() => ({
      x: 0,
      y: 0,
      width: 320,
      height: 300,
      top: 0,
      right: 320,
      bottom: 300,
      left: 0,
      toJSON: () => ({}),
    }));

    const rows = screen.getAllByTestId("chat-virtuoso-item");
    rows.forEach((row, index) => {
      row.getBoundingClientRect = vi.fn(() => {
        if (index === 0) {
          return {
            x: 0,
            y: -140,
            width: 320,
            height: 80,
            top: -140,
            right: 320,
            bottom: -60,
            left: 0,
            toJSON: () => ({}),
          };
        }
        const top = 40 + (index - 1) * 80 + (expanded ? 64 : 0);
        return {
          x: 0,
          y: top,
          width: 320,
          height: 80,
          top,
          right: 320,
          bottom: top + 80,
          left: 0,
          toJSON: () => ({}),
        };
      });
    });

    const button = screen.getByRole("button", {
      name: /expiring anchor tool/i,
    });
    fireEvent.pointerDown(button);
    vi.advanceTimersByTime(600);
    fireEvent.click(button);
    expect(animationFrames.length).toBeGreaterThanOrEqual(1);

    act(() => {
      animationFrames[0](performance.now());
    });

    expect(scroller.scrollTop).toBe(184);
  });
});
