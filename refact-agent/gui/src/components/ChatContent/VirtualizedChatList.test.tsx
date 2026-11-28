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
  atBottomStateChange?: (atBottom: boolean) => void;
  followOutput?: (isAtBottom: boolean) => false | "auto" | "smooth";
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

describe("VirtualizedChatList", () => {
  beforeEach(() => {
    (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ = [];
    vi.restoreAllMocks();
    setElementHeight(768);
    vi.useRealTimers();
  });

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
    expect(call?.followOutput?.(true)).toBe("auto");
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
    expect(call?.followOutput?.(false)).toBe("auto");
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
    expect(call?.followOutput?.(false)).toBe("auto");
    fireEvent.pointerDown(scroller);
    scroller.scrollTop = 40;
    fireEvent.scroll(scroller);

    expect(screen.getByTitle("Follow stream")).toBeInTheDocument();
    expect(call?.followOutput?.(false)).toBe(false);
  });

  test("keeps following recently changed output after streaming ends", () => {
    const { rerender } = render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming={false}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    rerender(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={[...items, { key: "task-done", text: "task done" }]}
          isStreaming={false}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const call = getVirtuosoCalls().at(-1);
    expect(call?.followOutput?.(false)).toBe("auto");
  });

  test("does not grant post-stream follow when items are recreated without output change", () => {
    vi.useFakeTimers();
    const { rerender } = render(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={items}
          isStreaming={false}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const firstCall = getVirtuosoCalls().at(-1);
    expect(firstCall?.followOutput?.(false)).toBe("auto");
    vi.advanceTimersByTime(300);

    rerender(
      <div style={{ height: 400 }}>
        <VirtualizedChatList
          items={[...items]}
          isStreaming={false}
          renderItem={(item) => <div>{item.text}</div>}
        />
      </div>,
    );

    const secondCall = getVirtuosoCalls().at(-1);
    expect(secondCall?.followOutput?.(false)).toBe(false);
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
    expect(call?.followOutput?.(false)).toBe(false);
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
    expect(call?.followOutput?.(false)).toBe("auto");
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
