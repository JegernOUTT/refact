import { fireEvent, screen } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import type { ListRange } from "react-virtuoso";
import { beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { render, reportMutationsPromptly } from "../../utils/test-utils";
import {
  RESTORE_FRAME_COUNT,
  useChatScrollAnchor,
} from "./useChatScrollAnchor";
import { VirtualizedChatList } from "./VirtualizedChatList";

// The test setup already loaded the list with a mock Virtuoso. Run the build
// that the app bundles, with our patch.
vi.hoisted(() => vi.resetModules());
// A test that runs out of time goes on during the next one.
vi.setConfig({ testTimeout: 30_000 });
vi.mock("react-virtuoso", () =>
  vi.importActual("../../../node_modules/react-virtuoso/dist/index.mjs"),
);

const VIEW = 600;
const ROW = 48;
const FOOTER = 60;
type Item = { key: string };

const heights = new Map<string, number>();
const resized = new Map<string, number>();
// What a row has above its button.
const insets = new Map<string, number>();
const observers = new Set<LayoutObserver>();
const tops = new WeakMap<Element, number>();
const scrolls: number[] = [];
let reportedTop = 0;
let reportedRange: ListRange | undefined;

const px = (value: string | undefined) => Number.parseFloat(value ?? "") || 0;
const keyOf = (row: Element) =>
  row
    .querySelector("[data-chat-scroll-anchor-key]")
    ?.getAttribute("data-chat-scroll-anchor-key") ?? "";
const rowHeight = (row: Element) =>
  (heights.get(keyOf(row)) ?? ROW) + (insets.get(keyOf(row)) ?? 0);
const rowsHeight = (rows: Element[]) =>
  rows.reduce((sum, row) => sum + rowHeight(row), 0);
const shiftOf = ({ style }: HTMLElement) =>
  px(/translateY\((.+)px\)/.exec(style.transform)?.[1]) +
  px(style.translate.split(" ")[1]);
const pageOf = (element: Element) =>
  element.closest<HTMLElement>("[data-viewport-type]");

const listHeight = ({ style, children }: HTMLElement) =>
  px(style.paddingTop) +
  rowsHeight(Array.from(children)) +
  px(style.paddingBottom);
// While older history remains, a list shorter than the view sits at its bottom.
const marginOf = (list: HTMLElement) => {
  if (list.style.marginTop !== "auto") return px(list.style.marginTop);
  const aligned = pageOf(list)?.style.display === "flex";
  return aligned ? Math.max(0, VIEW - FOOTER - listHeight(list)) : 0;
};

function rectOf(element: Element) {
  const page = pageOf(element);
  const list = page?.querySelector<HTMLElement>("[data-chat-virtualized-rows]");
  if (!page || !list || element === page) return new DOMRect(0, 0, 800, VIEW);
  const start =
    shiftOf(page) - screen.getByTestId("virtuoso-scroller").scrollTop;
  if (element.compareDocumentPosition(list) & Node.DOCUMENT_POSITION_FOLLOWING)
    return new DOMRect(0, start, 800, 0);
  const top = start + marginOf(list);
  if (!list.contains(element))
    return new DOMRect(0, top + listHeight(list), 800, FOOTER);
  const rows = Array.from(list.children);
  const row = rows.find((child) => child.contains(element));
  if (!row) return new DOMRect(0, top + shiftOf(list), 800, rowsHeight(rows));
  const above = rowsHeight(rows.slice(0, rows.indexOf(row)));
  const inset = element.matches("button") ? insets.get(keyOf(row)) ?? 0 : 0;
  return new DOMRect(
    0,
    top + shiftOf(list) + px(list.style.paddingTop) + above + inset,
    800,
    rowHeight(row) - inset,
  );
}

function scrollHeightOf(element: Element) {
  const list = element.querySelector<HTMLElement>(
    "[data-chat-virtualized-rows]",
  );
  const page = list && pageOf(list);
  if (!page) return VIEW;
  return (
    shiftOf(page) +
    marginOf(list) +
    listHeight(list) +
    // As Chrome does: the footer still ends a page whose rows are shifted up.
    Math.max(FOOTER, shiftOf(list))
  );
}

const depthOf = (element: Element | null): number =>
  element ? 1 + depthOf(element.parentElement) : 0;

class LayoutObserver implements ResizeObserver {
  private readonly targets = new Map<Element, number | undefined>();
  private resized: Element[] = [];
  constructor(private readonly callback: ResizeObserverCallback) {
    observers.add(this);
  }
  // As in Chrome, observing an element again does not report it again.
  observe(target: Element) {
    if (!this.targets.has(target)) this.targets.set(target, undefined);
  }
  unobserve(target: Element) {
    this.targets.delete(target);
  }
  disconnect() {
    this.targets.clear();
  }
  // Collects what was resized below that depth since its last report.
  gather(depth: number) {
    this.resized = Array.from(this.targets.keys()).filter(
      (target) =>
        depthOf(target) > depth &&
        rectOf(target).height !== this.targets.get(target),
    );
    return Math.min(...this.resized.map(depthOf));
  }
  report() {
    const entries = this.resized
      .filter((target) => this.targets.has(target))
      .map((target) => {
        const contentRect = rectOf(target);
        this.targets.set(target, contentRect.height);
        return { target, contentRect } as unknown as ResizeObserverEntry;
      });
    this.resized = [];
    if (entries.length) this.callback(entries, this);
  }
}

// One browser frame: the scroll event, animation frames, layout, then resize
// observers, with a render after each. `onFrame` sees what would be painted.
async function frame(count = 1, onFrame?: () => void) {
  const scroller = screen.getByTestId("virtuoso-scroller");
  for (let i = 0; i < count; i++) {
    await act(async () => {
      if (scroller.scrollTop !== reportedTop) {
        reportedTop = scroller.scrollTop;
        fireEvent.scroll(scroller);
      }
      vi.advanceTimersByTime(16);
      await Promise.resolve();
    });
    for (const [key, height] of resized) heights.set(key, height);
    resized.clear();
    // Chrome collects before it reports. What a report resizes in turn waits
    // for the next frame, unless it is deeper.
    for (let depth = 0; depth < Infinity; ) {
      const depths = new Map(
        Array.from(observers, (observer) => [observer, observer.gather(depth)]),
      );
      depth = Math.min(...depths.values());
      for (const [observer, found] of depths) {
        if (found === Infinity) continue;
        await act(async () => {
          observer.report();
          await Promise.resolve();
        });
      }
    }
    onFrame?.();
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  reportMutationsPromptly();
  onTestFinished(() => {
    vi.useRealTimers();
  });
  heights.clear();
  resized.clear();
  insets.clear();
  observers.clear();
  reportedTop = 0;
  reportedRange = undefined;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", LayoutObserver);
  // happy-dom has no CSS translate; keep the inline value readable.
  Object.defineProperty(CSSStyleDeclaration.prototype, "translate", {
    configurable: true,
    writable: true,
    value: "",
  });
  const proto = HTMLElement.prototype;
  Object.defineProperties(proto, {
    offsetParent: { configurable: true, get: () => document.body },
    scrollBy: {
      configurable: true,
      writable: true,
      value(this: HTMLElement, { top = 0 }: ScrollToOptions) {
        this.scrollTop += top;
      },
    },
    scrollTo: {
      configurable: true,
      writable: true,
      value(this: HTMLElement, { top = 0 }: ScrollToOptions) {
        this.scrollTop = top;
      },
    },
    scrollTop: {
      configurable: true,
      get(this: HTMLElement) {
        const end = Math.max(0, scrollHeightOf(this) - VIEW);
        tops.set(this, Math.min(tops.get(this) ?? 0, end));
        return tops.get(this);
      },
      set(this: HTMLElement, top: number) {
        tops.set(this, Math.max(0, top));
        scrolls.push(this.scrollTop);
      },
    },
  });
  vi.spyOn(proto, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    return rectOf(this);
  });
  for (const side of ["offsetHeight", "clientHeight"] as const)
    vi.spyOn(proto, side, "get").mockImplementation(function (
      this: HTMLElement,
    ) {
      return rectOf(this).height;
    });
  // Chrome rounds this one, but not the offset it allows.
  vi.spyOn(proto, "scrollHeight", "get").mockImplementation(function (
    this: HTMLElement,
  ) {
    return Math.round(scrollHeightOf(this));
  });
});

const range = (prefix: string, length: number): Item[] =>
  Array.from({ length }, (_, i) => ({ key: `${prefix}-${i}` }));

function Row({ name }: { name: string }) {
  const preserve = useChatScrollAnchor();
  return (
    <button
      data-member-key={insets.has(name) ? name : undefined}
      onClick={(event) => {
        preserve(() => undefined, { trigger: event });
      }}
    >
      {name}
    </button>
  );
}

async function open(length = 40) {
  const list = (items: Item[], firstItemIndex: number, unloaded = true) => (
    <VirtualizedChatList
      items={items}
      firstItemIndex={firstItemIndex}
      initialScrollIndex={items.length - 1}
      renderItem={(item) => <Row name={item.key} />}
      footer="Footer"
      hasOlderHistory
      alignToBottom={unloaded}
      onRangeChanged={(range) => {
        reportedRange = range;
      }}
    />
  );
  const { rerender } = render(list(range("k", length), 1000));
  const scroller = screen.getByTestId("virtuoso-scroller");
  const rows = scroller.querySelector<HTMLElement>(
    "[data-chat-virtualized-rows]",
  );
  if (!rows) throw new Error("expected the row list");
  rows.style.rowGap = "0px";
  await frame(20);
  expect(rows).toBeVisible();
  return {
    scroller,
    rows,
    mounted: () => Array.from(rows.children),
    reading: () => {
      const row = Array.from(rows.children).find((child) => {
        const { top, bottom } = child.getBoundingClientRect();
        return bottom > 0 && top < VIEW;
      });
      if (!row) throw new Error("the transcript went blank");
      return row;
    },
    distanceToEnd: () => scrollHeightOf(scroller) - VIEW - scroller.scrollTop,
    footerTop: () => screen.getByText("Footer").getBoundingClientRect().top,
    update: (...contents: Parameters<typeof list>) => {
      rerender(list(...contents));
    },
    wheel: (pixels: number) => {
      fireEvent.wheel(scroller, { deltaY: pixels });
      scroller.scrollTop += pixels;
    },
  };
}

// Follows a row on the screen from now on.
function follow(key: string) {
  const row = screen.getByText(key);
  const { top } = row.getBoundingClientRect();
  const painted: (number | undefined)[] = [];
  return {
    watch: (count: number) =>
      frame(count, () =>
        painted.push(screen.queryByText(key)?.getBoundingClientRect().top),
      ),
    expectUnmoved: () => {
      expect(top).toBeGreaterThanOrEqual(0);
      expect(top).toBeLessThan(VIEW);
      expect(painted).toEqual(painted.map(() => top));
      expect(screen.getByText(key)).toBe(row);
    },
  };
}

// Reads `key` in a chat that ends with a tall reply.
async function readAt(key: string, up: number) {
  heights.set("k-39", 3000);
  const chat = await open();
  chat.wheel(-up);
  await frame(6);
  return { ...chat, ...follow(key) };
}

test("wheeling up through unmeasured rows moves the reader by the wheel alone", async () => {
  const mixed = [94.4, 32, 2308.6, 334.2, 48, 1200.5];
  for (const [i, { key }] of range("k", 40).entries())
    heights.set(key, mixed[i % mixed.length]);
  const { scroller, reading, wheel } = await open();
  const drift: number[] = [];
  while (scroller.scrollTop > 400) {
    const row = reading();
    const { top } = row.getBoundingClientRect();
    wheel(-400);
    await frame(3, () =>
      drift.push(row.getBoundingClientRect().top - top - 400),
    );
  }
  expect(drift.length).toBeGreaterThan(150);
  expect(Math.max(...drift.map(Math.abs))).toBeLessThan(1);
});

test.each([
  { pages: [120], apart: 0 },
  { pages: [60, 60], apart: 0 },
  { pages: [80, 40], apart: 0 },
  { pages: [60, 60], apart: 1 },
  { pages: [40, 80], apart: 1 },
])(
  "a row that resizes while $pages older rows are prepended $apart frames apart keeps its height, and the reader their place",
  async ({ pages, apart }) => {
    const { scroller, update, watch, expectUnmoved } = await readAt(
      "k-30",
      3000,
    );
    const items = range("k", 40);
    for (const [page, length] of pages.entries()) {
      items.unshift(...range(`older-${page}`, length));
      update([...items], 1040 - items.length);
      await watch(apart);
    }
    resized.set("k-39", 3060);
    await watch(10);
    expectUnmoved();
    expect(scroller.scrollHeight).toBe(159 * ROW + 3060 + FOOTER);
  },
);

test.each([
  { size: 200, pixels: -100, focused: false },
  { size: 200, pixels: -100, focused: true },
  { size: 20, pixels: -100, focused: false },
  { size: 200, pixels: 100, focused: false },
  { size: 20, pixels: 100, focused: false },
])(
  "a row above that turns $size px tall just before a wheel moves the reader by the wheel alone ($pixels px, focus just moved: $focused)",
  async ({ size, pixels, focused }) => {
    const { wheel } = await readAt("k-30", 3000);
    const row = screen.getByText("k-30");
    const { top } = row.getBoundingClientRect();
    const painted: number[] = [];
    if (focused) row.focus();
    heights.set("k-28", size);
    wheel(pixels);
    await frame(6, () => painted.push(row.getBoundingClientRect().top - top));
    expect(painted).toEqual(painted.map(() => -pixels));
  },
);

test("a row above that resizes just before the first wheel up is not taken for scrolling", async () => {
  const { wheel } = await open();
  const row = screen.getByText("k-33");
  const { top } = row.getBoundingClientRect();
  const painted: number[] = [];
  heights.set("k-25", 200);
  wheel(-100);
  await frame(6, () => painted.push(row.getBoundingClientRect().top - top));
  expect(painted).toEqual(painted.map(() => 100));
});

// A tall row above the view, close enough to the end that losing it leaves the
// page too short for the reader's offset.
async function readNearEnd(away: number) {
  heights.set("k-20", 2000);
  const chat = await open();
  chat.wheel(-away);
  await frame(6);
  return {
    ...chat,
    shrink: () => {
      heights.set("k-20", ROW + 0.8);
    },
    grow: () => {
      heights.set("k-39", 500);
    },
  };
}

test("a page that gets shorter reports its new end as a scroll, which is not the reader's", async () => {
  const { shrink, grow, distanceToEnd } = await readNearEnd(100);
  const { watch, expectUnmoved } = follow("k-33");
  shrink();
  await watch(60);
  grow();
  await watch(6);
  expectUnmoved();
  expect(distanceToEnd()).toBeCloseTo(100 + 500 - ROW);
});

// "|" is a new frame. The browser scrolls from the end of a page that got
// shorter, and the wheel event can come a frame before its scroll.
test.each([
  { pixels: -100, away: 100, order: "shrink scroll event" },
  { pixels: -100, away: FOOTER / 2, order: "shrink scroll event" },
  { pixels: -100, away: 100, order: "shrink event | scroll" },
  { pixels: 100, away: 300, order: "shrink event | scroll" },
  { pixels: -100, away: 100, order: "event shrink render | scroll" },
])(
  "a wheel of $pixels px moves the reader by itself alone, though the page got shorter ($order)",
  async ({ pixels, away, order }) => {
    const { scroller, shrink, grow, update } = await readNearEnd(away);
    const row = screen.getByText("k-30");
    const { top } = row.getBoundingClientRect();
    const painted: number[] = [];
    const watch = (count: number) =>
      frame(count, () =>
        painted.push(Math.round(row.getBoundingClientRect().top - top)),
      );
    const steps: Record<string, () => unknown> = {
      shrink,
      event: () => fireEvent.wheel(scroller, { deltaY: pixels }),
      scroll: () => (scroller.scrollTop += pixels),
      render: () => {
        update(range("k", 40), 1000);
      },
      "|": () => watch(1),
    };
    for (const step of order.split(" ")) await steps[step]();
    await watch(6);
    grow();
    await watch(6);
    expect(painted.splice(-12)).toEqual(
      Array.from({ length: 12 }, () => -pixels),
    );
    expect(painted).toEqual(order.includes("|") ? [0] : []);
  },
);

test("a wheel up as the page gets shorter below the reader starts from its new end", async () => {
  heights.set("k-39", 500);
  const { scroller, wheel, distanceToEnd } = await open();
  wheel(-300);
  await frame(6);
  heights.set("k-39", ROW);
  scroller.scrollTop -= 100;
  fireEvent.wheel(scroller, { deltaY: -100 });
  const painted: number[] = [];
  await frame(6, () => painted.push(distanceToEnd()));
  expect(painted).toEqual(painted.map(() => 100));
});

test("a page too short to keep the reader's place still lets them scroll away from its end", async () => {
  heights.set("k-39", 500);
  const { update, wheel } = await open();
  wheel(-300);
  await frame(6);
  update(range("k", 39), 1000);
  await frame(6);
  const row = screen.getByText("k-33");
  const { top } = row.getBoundingClientRect();
  const painted: number[] = [];
  wheel(-100);
  await frame(6, () => painted.push(row.getBoundingClientRect().top - top));
  expect(painted).toEqual(painted.map(() => 100));
});

test("a touch away from the end of a page that got shorter is kept as a row above grows", async () => {
  heights.set("k-0", 2800);
  heights.set("k-1", 500);
  heights.set("k-2", 240);
  const { scroller, wheel } = await open(3);
  wheel(-100);
  await frame(6);
  heights.set("k-2", 40);
  await frame(6);
  const row = screen.getByText("k-1");
  const { top } = row.getBoundingClientRect();
  const painted: number[] = [];
  fireEvent.touchStart(scroller);
  heights.set("k-0", 3200);
  scroller.scrollTop -= 50;
  fireEvent.touchMove(scroller);
  await frame(6, () => painted.push(row.getBoundingClientRect().top - top));
  expect(painted).toEqual(painted.map(() => 50));
});

// So few rows are always mounted: only measurements change what Virtuoso knows.
async function openSmall(sizes: number[], top: number) {
  for (const [i, size] of sizes.entries()) heights.set(`k-${i}`, size);
  const chat = await open(sizes.length);
  chat.wheel(top - chat.scroller.scrollTop);
  await frame(6);
  return {
    ...chat,
    place: (key: string) => screen.getByText(key).getBoundingClientRect().top,
    // Holds the reader where a resize has moved them, before it is measured.
    commit: () => {
      chat.update(range("k", sizes.length), 1000);
    },
  };
}

describe("a page that is shifted to hold the reader is not one without a scroll range", () => {
  test("as the row above resizes twice", async () => {
    const { commit } = await openSmall([400, 700, 240], 150);
    const { watch, expectUnmoved } = follow("k-1");
    heights.set("k-0", 1400);
    commit();
    heights.set("k-0", 500);
    await watch(6);
    expectUnmoved();
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });

  test("as rows resize on both sides", async () => {
    const { commit } = await openSmall([300, 200, 640], 20);
    heights.set("k-0", 1300);
    heights.set("k-2", 20);
    commit();
    await frame(6);
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });

  test("as the row above is shorter for a moment", async () => {
    await openSmall([500, 280, 50], 220);
    const { watch, expectUnmoved } = follow("k-1");
    requestAnimationFrame(() => heights.set("k-0", 500));
    heights.set("k-0", 180);
    await watch(6);
    expectUnmoved();
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });

  test("as a click is done holding the row", async () => {
    const { commit } = await openSmall([100, 100, 100], 0);
    fireEvent.click(screen.getByText("k-1"));
    await frame(RESTORE_FRAME_COUNT - 1);
    heights.set("k-0", 500);
    commit();
    await frame(6);
    expect(screen.getByTitle("Follow stream")).toBeVisible();
  });
});

test("a hold that ends without a measurement leaves the reader on the row in the middle", async () => {
  const sizes = [900, 100, 50, 300, 150, 200, 900];
  const { scroller } = await openSmall(sizes, 1250);
  requestAnimationFrame(() => heights.set("k-1", 100));
  heights.set("k-1", 200);
  scroller.scrollTop -= 450;
  fireEvent.wheel(scroller, { deltaY: -450 });
  await frame(2);
  const { watch, expectUnmoved } = follow("k-3");
  heights.set("k-4", 250);
  await watch(6);
  expectUnmoved();
});

test("a page that is too short right after a hold still gives the reader their place back", async () => {
  const { scroller, place } = await openSmall([1250, 100, 390], 1010);
  const start = place("k-1");
  heights.set("k-0", 1750);
  scroller.scrollTop -= 10;
  fireEvent.wheel(scroller, { deltaY: -10 });
  heights.set("k-2", 90);
  await frame(6);
  expect(place("k-1")).toBe(start + 110);
  heights.set("k-2", 390);
  await frame(6);
  expect(place("k-1")).toBe(start + 10);
});

test("a page that starts below the reader's place right after a hold still gives it back", async () => {
  const { scroller, place } = await openSmall([400, 500, 900], 160);
  heights.set("k-0", 100);
  scroller.scrollTop -= 20;
  fireEvent.wheel(scroller, { deltaY: -20 });
  await frame(6);
  expect(place("k-1")).toBe(100);
  heights.set("k-0", 400);
  await frame(6);
  expect(place("k-1")).toBe(260);
});

test.each(["Find in page", "Focus"])(
  "%s near the top ends where the browser scrolled, though the first row grew just before",
  async (seek) => {
    const { scroller, place } = await openSmall([230, 40, 2000], 100);
    if (seek === "Focus") screen.getByText("k-1").focus();
    else vi.advanceTimersByTime(1000);
    heights.set("k-0", 350);
    scroller.scrollTop = 70;
    await frame(6);
    expect(place("k-1")).toBe(280);
  },
);

test("Home reaches the top of a page that is shifted to hold the reader", async () => {
  const { scroller, commit } = await openSmall([600, 700, 1240], 480);
  heights.set("k-0", 1100);
  commit();
  fireEvent.keyDown(scroller, { key: "Home" });
  await frame(6);
  expect(scroller.scrollTop).toBe(0);
});

test("Home protects the place it leads to, not where a shifted page had it", async () => {
  const { scroller, commit, place } = await openSmall([240, 700, 1240], 380);
  heights.set("k-0", 120);
  commit();
  fireEvent.keyDown(scroller, { key: "Home" });
  await frame(6);
  expect(place("k-1")).toBe(120);
  heights.set("k-0", 320);
  await frame(6);
  expect(place("k-1")).toBe(120);
});

test.each(["Follow", "End"])(
  "%s heads for the end of the page, not where it ends while it is shifted",
  async (way) => {
    const { scroller } = await openSmall([950, 600, 990], 900);
    // The list keeps its height, so Virtuoso measures only in the next frame.
    heights.set("k-0", 1450);
    heights.set("k-2", 490);
    await frame();
    expect(scroller.scrollHeight - VIEW).toBe(1500);
    if (way === "End") fireEvent.keyDown(scroller, { key: way });
    else fireEvent.click(screen.getByTitle("Follow stream"));
    expect(scroller.scrollTop).toBe(2000);
  },
);

// The list keeps its height then, which is all that Virtuoso observes.
describe("rows that resize by the same amount above and below the reader", () => {
  test("leave the top of the chat in reach", async () => {
    const { rows, wheel, place } = await openSmall([200, 300, 700], 0);
    const { watch, expectUnmoved } = follow("k-1");
    const page = pageOf(rows);
    heights.set("k-0", 350);
    heights.set("k-2", 550);
    await watch(1);
    expect(page?.style.translate).toBe("0 -150px");
    await watch(1);
    expect(page?.style.translate).toBe("");
    await watch(4);
    expectUnmoved();
    for (let notch = 0; notch < 3; notch++) {
      wheel(-100);
      await frame();
    }
    expect(place("k-0")).toBe(0);
  });

  test("do not keep a chat without a scroll range from following again after a click", async () => {
    const { distanceToEnd } = await openSmall([120, 100, 250], 0);
    fireEvent.click(screen.getByText("k-1"));
    await frame(RESTORE_FRAME_COUNT - 3);
    heights.set("k-0", 220);
    heights.set("k-2", 150);
    await frame(12);
    heights.set("k-2", 1150);
    await frame(6);
    expect(distanceToEnd()).toBe(0);
  });
});

// Reads the button in the long reply that ends the chat.
async function readReply() {
  insets.set("k-39", 200);
  heights.set("k-39", 1000);
  const { scroller, update } = await open();
  const wheel = (pixels: number) => {
    scroller.scrollTop += pixels;
    fireEvent.wheel(scroller, { deltaY: pixels });
  };
  wheel(-700);
  await frame(6);
  const reply = screen.getByText("k-39");
  const { top } = reply.getBoundingClientRect();
  return {
    wheel,
    commit: () => {
      update(range("k", 40), 1000);
    },
    // Where it is painted, from where it was.
    painted: async (count: number) => {
      const places: number[] = [];
      await frame(count, () =>
        places.push(reply.getBoundingClientRect().top - top),
      );
      expect(screen.getByText("k-39")).toBe(reply);
      return new Set(places);
    },
  };
}

// Far more than there is below the reader: Virtuoso would find no rows there.
test.each(["a wheel", "a commit and a wheel"])(
  "a reply that grows by screens above the reader just before %s moves them by the wheel alone",
  async (event) => {
    const { wheel, commit, painted } = await readReply();
    insets.set("k-39", 3000);
    if (event !== "a wheel") commit();
    wheel(-100);
    expect(await painted(6)).toEqual(new Set([100]));

    // Growth above that is measured by now is not to be held again with each
    // line the reply gets below.
    insets.set("k-39", 3100);
    await frame(2);
    scrolls.length = 0;
    for (let i = 1; i <= 3; i++) {
      heights.set("k-39", 1000 + 20 * i);
      commit();
      expect(await painted(1)).toEqual(new Set([100]));
    }
    expect(scrolls).toEqual([]);
  },
);

test("a reply that grows above the reader and shrinks below them before it is measured moves them by the wheel alone", async () => {
  const { wheel, painted } = await readReply();
  requestAnimationFrame(() => heights.set("k-39", 700));
  insets.set("k-39", 500);
  wheel(-50);
  expect(await painted(6)).toEqual(new Set([50]));
});

test("a row that grows by screens and is wheeled into view waits to be measured", async () => {
  heights.set("k-38", 334);
  heights.set("k-39", 1200);
  const { scroller, update, wheel } = await open();
  wheel(-900);
  await frame(6);
  const row = screen.getByText("k-38");
  const { top } = row.getBoundingClientRect();
  const painted: number[] = [];
  heights.set("k-37", 4394);
  scroller.scrollTop -= 400;
  fireEvent.wheel(scroller, { deltaY: -400 });
  update(range("k", 40), 1000);
  await frame(6, () => painted.push(row.getBoundingClientRect().top - top));
  expect(painted).toEqual(painted.map(() => 400));

  // Now it is the row being read, so it stays and the ones below move.
  const place = () => screen.getByText("k-37").getBoundingClientRect().top;
  const start = place();
  heights.set("k-37", 4494);
  await frame(6);
  expect(place()).toBe(start);
});

test.each(["at once", "in an animation frame", "in layout"])(
  "a row that is back at its height %s, before anyone measures it, leaves no shift behind",
  async (when) => {
    const { scroller, shrink } = await readNearEnd(100);
    const { watch, expectUnmoved } = follow("k-33");
    const back = () => heights.set("k-20", 2000);
    if (when === "in an animation frame") requestAnimationFrame(back);
    if (when === "in layout") resized.set("k-20", 2000);
    shrink();
    fireEvent.touchStart(scroller);
    if (when === "at once") back();
    await watch(6);
    expectUnmoved();
  },
);

test.each([
  { seek: "Focus", grown: "a row above" },
  { seek: "Focus", grown: "its own row" },
  { seek: "Find in page", grown: "a row above" },
  { seek: "Find in page", grown: "its own row" },
])(
  "$seek scrolls to a button, which stays there though $grown grew just before",
  async ({ seek, grown }) => {
    insets.set("k-33", 40);
    const { scroller } = await readAt("k-30", 3000);
    if (grown === "its own row") insets.set("k-33", 240);
    else heights.set("k-28", 240);
    const button = screen.getByText("k-33");
    // The wheel was just used; only focus tells that this is something else.
    if (seek === "Focus") button.focus();
    else vi.advanceTimersByTime(1000);
    scroller.scrollTop += button.getBoundingClientRect().top - 100;
    const painted: number[] = [];
    await frame(6, () => painted.push(button.getBoundingClientRect().top));
    expect(painted).toEqual(painted.map(() => 100));
  },
);

test("an arrow key after a focus change moves the reader by its scroll alone", async () => {
  const { scroller, place } = await openSmall([400, 700, 940], 300);
  const button = screen.getByText("k-1");
  button.focus();
  fireEvent.keyDown(button, { key: "ArrowDown" });
  heights.set("k-0", 550);
  scroller.scrollTop += 40;
  await frame(6);
  expect(place("k-1")).toBe(60);
});

test("Home at the top of the page still protects the reader's place there", async () => {
  const { scroller } = await open();
  for (let press = 0; press < 2; press++) {
    fireEvent.keyDown(scroller, { key: "Home" });
    await frame(6);
  }
  const { watch, expectUnmoved } = follow("k-5");
  heights.set("k-1", 168);
  await watch(6);
  expectUnmoved();
});

test("the footer stays with the rows while others above them are measured", async () => {
  const mixed = [94, 32, 2308, 334, 10, 1200];
  for (const [i, { key }] of range("k", 40).entries())
    heights.set(key, mixed[i % mixed.length]);
  const { scroller, footerTop, wheel } = await open();
  const drift: number[] = [];
  while (scroller.scrollTop > 400) {
    const top = footerTop();
    wheel(-400);
    await frame(3, () => drift.push(footerTop() - top - 400));
  }
  expect(drift.length).toBeGreaterThan(150);
  expect(drift).toEqual(drift.map(() => 0));
});

test("older rows far taller than estimated never evict the rows being read", async () => {
  const { update, watch, expectUnmoved } = await readAt("k-0", 4332);
  const older = range("older", 12);
  for (const { key } of older) heights.set(key, 800);
  scrolls.length = 0;
  update([...older, ...range("k", 40)], 988);
  await watch(10);
  expectUnmoved();
  // Once for the estimate, once for the measured rows, and no corrections.
  expect(scrolls).toEqual([12 * ROW, 12 * 800]);
});

test("an archive that is dropped and loaded again keeps every known height", async () => {
  const { scroller, update, watch, expectUnmoved } = await readAt("k-30", 3000);
  const older = range("older", 60);
  update([...older, ...range("k", 40)], 940);
  await watch(6);
  update(range("k", 40), 1000);
  await watch(6);
  resized.set("k-39", 3060);
  await watch(6);
  expect(scroller.scrollHeight).toBe(39 * ROW + 3060 + FOOTER);
  update([...older, ...range("k", 40)], 940);
  await watch(6);
  expectUnmoved();
  expect(scroller.scrollHeight).toBe(99 * ROW + 3060 + FOOTER);
});

test("rows deleted below the reader renumber the range that was reported", async () => {
  const { mounted, update, wheel } = await readAt("k-0", 4332);
  const items = [...range("older", 120), ...range("k", 40)];
  const expectReported = (first: number) => {
    const top = keyOf(mounted()[0]);
    expect(reportedRange?.startIndex).toBe(
      first + items.findIndex(({ key }) => key === top),
    );
  };
  update([...items], 880);
  await frame(6);
  wheel(-4000);
  await frame(6);
  expectReported(880);
  items.splice(80, 10);
  update([...items], 890);
  await frame(6);
  expectReported(890);
});

test("a new range listener hears which rows are on the page", async () => {
  // So few tall rows are all mounted: no scroll changes their range.
  for (const { key } of range("k", 5)) heights.set(key, 400);
  const { update, wheel } = await open(5);
  reportedRange = undefined;
  update(range("later", 5), 1000);
  await frame(4);
  wheel(-400);
  await frame(4);
  expect(reportedRange).toEqual({ startIndex: 1000, endIndex: 1004 });
});

test("dropping an archive of tall rows compensates for them only once", async () => {
  const older = range("older", 12);
  for (const { key } of older) heights.set(key, 200);
  const { update, wheel } = await readAt("k-0", 4332);
  update([...older, ...range("k", 40)], 988);
  await frame(6);
  wheel(1450);
  await frame(20);
  // Virtuoso compensates only right after an upward scroll.
  wheel(-10);
  await frame(1);
  const { watch, expectUnmoved } = follow("k-30");
  update(range("k", 40), 1000);
  await watch(6);
  expectUnmoved();
});

const nearTheReader = { "k-25": 2000, "k-29": 1200 };
// Both deletions make the tall row, the first one mounted, look short.
const firstMounted = { "k-21": 4000, "k-25": 400 };
test.each<{ gone: string[]; tall: Record<string, number> }>([
  { gone: ["k-5"], tall: nearTheReader },
  { gone: ["k-28"], tall: nearTheReader },
  { gone: ["k-28", "k-27"], tall: nearTheReader },
  { gone: ["k-28", "k-27"], tall: firstMounted },
])(
  "deleting $gone above the reader leaves them in place",
  async ({ gone, tall }) => {
    for (const [key, height] of Object.entries(tall)) heights.set(key, height);
    const { update, watch, expectUnmoved } = await readAt("k-30", 3000);
    let items = range("k", 40);
    for (const key of gone) {
      items = items.filter((item) => item.key !== key);
      update(items, 1000);
      await watch(1);
    }
    resized.set("k-39", 3060);
    await watch(6);
    expectUnmoved();
    expect(
      screen.getByText("k-39").closest("[data-known-size]"),
    ).toHaveAttribute("data-known-size", "3060");
  },
);

test("history that arrives in two pages never blanks the live end", async () => {
  const { mounted, distanceToEnd, update } = await open();
  const painted: [string, number][] = [];
  const watch = () =>
    frame(1, () =>
      painted.push([keyOf(mounted().at(-1) ?? document.body), distanceToEnd()]),
    );
  update([...range("a", 60), ...range("k", 40)], 940);
  await watch();
  update([...range("b", 60), ...range("a", 60), ...range("k", 40)], 880);
  for (let i = 0; i < 8; i++) await watch();
  expect(painted).toEqual(painted.map(() => ["k-39", 0]));
});

test.each([
  { state: "it follows", click: false, apart: 1 },
  { state: "it follows", click: false, apart: 2 },
  { state: "it follows", click: false, apart: 3 },
  { state: "a click holds it", click: true, apart: 1 },
  { state: "a click holds it", click: true, apart: 2 },
  { state: "a click holds it", click: true, apart: 3 },
])(
  "older rows that load $apart frames apart above a short transcript leave it in place while $state",
  async ({ click, apart }) => {
    const { update } = await open(4);
    const { watch, expectUnmoved } = follow("k-1");
    if (click) fireEvent.click(screen.getByText("k-1"));
    const items = range("k", 4);
    for (const [page, length] of [2, 4, 12].entries()) {
      items.unshift(...range(`older-${page}`, length));
      update([...items], 1004 - items.length);
      await watch(apart);
    }
    await watch(6);
    expectUnmoved();
  },
);

test.each([2, 12, 120])(
  "the last %i rows of the archive leave the reader in place",
  async (length) => {
    const { update, watch, expectUnmoved } = await readAt("k-0", 4332);
    update(
      [...range("first", length), ...range("k", 40)],
      1000 - length,
      false,
    );
    await watch(8);
    expectUnmoved();
  },
);

test.each([
  { pages: [12], click: false },
  { pages: [12], click: true },
  { pages: [2, 12], click: false },
  { pages: [2, 12], click: true },
])(
  "an archive that ends with $pages rows leaves a short transcript in place (held by a click: $click)",
  async ({ pages, click }) => {
    const { update } = await open(4);
    const { watch, expectUnmoved } = follow("k-1");
    if (click) fireEvent.click(screen.getByText("k-1"));
    const items = range("k", 4);
    for (const [page, length] of pages.entries()) {
      items.unshift(...range(`older-${page}`, length));
      const last = page === pages.length - 1;
      update([...items], 1004 - items.length, !last);
    }
    await watch(8);
    expectUnmoved();
  },
);

// Mulberry32: a failing seed repeats the same edits.
function random(seed: number) {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let value = Math.imul(state ^ (state >>> 15), state | 1);
    value ^= value + Math.imul(value ^ (value >>> 7), value | 61);
    return ((value ^ (value >>> 14)) >>> 0) / 2 ** 32;
  };
}

test("a drag that goes on while tall rows settle shows rows that stay put", async () => {
  const older = range("older", 120);
  for (const { key } of older) heights.set(key, 1200);
  const { scroller, update, reading } = await readAt("k-30", 3000);
  update([...older, ...range("k", 40)], 880);
  await frame(20);
  fireEvent.pointerDown(scroller);
  for (const top of [5000, 1000]) {
    scroller.scrollTop = top;
    await frame(1);
    expect(reading()).toBeVisible();
  }
  const row = reading();
  const { top } = row.getBoundingClientRect();
  await frame(4, () => {
    expect(row.getBoundingClientRect().top).toBe(top);
  });
});

test.each([1, 2, 3, 4, 5, 6])(
  "random edits around the reader never move them (seed %i)",
  async (seed) => {
    const next = random(seed);
    const pick = <T,>(values: readonly T[]) =>
      values[Math.floor(next() * values.length)];
    // Virtuoso models whole pixels, so fractions add up over several rows.
    const whole = seed % 2 === 1;
    const slack = whole ? 0 : 4;
    const height = () => {
      const exact = pick([32, 48, 94.4, 334.2, 1200.5, 2812, 4394.3]);
      return whole ? Math.floor(exact) : exact;
    };
    const add = (prefix: string, count: number) => {
      const added = range(prefix, count);
      for (const { key } of added) heights.set(key, height());
      return added;
    };
    let items = add("k", 40);
    let first = 1000;
    const { scroller, rows, mounted, reading, update, wheel } = await open();
    const moves: [step: number, edit: string, pixels: number][] = [];

    for (let step = 0; step < 50; step++) {
      const { bottom } = mounted().slice(-1)[0].getBoundingClientRect();
      const roomBelow = bottom + px(rows.style.paddingBottom) - VIEW;
      if (roomBelow < 100) {
        wheel(-900);
        await frame(3);
        continue;
      }
      const row = reading();
      const { top } = row.getBoundingClientRect();
      const reader = items.findIndex(({ key }) => key === keyOf(row));
      const archived = 1000 - first;
      let wheeled = 0;
      const away = mounted().filter((child) => {
        const box = child.getBoundingClientRect();
        return box.bottom <= 0 || box.top >= VIEW;
      });
      const resizeAway = (sizes: Map<string, number>) => {
        if (away.length) sizes.set(keyOf(pick(away)), height());
      };
      const check = () => {
        const moved = row.getBoundingClientRect().top - top - wheeled;
        if (!row.isConnected || Math.abs(moved) > slack)
          moves.push([step, edit, moved]);
      };
      const edits: Record<string, () => void | Promise<void>> = {
        "wheel up": () => {
          wheeled = Math.min(400, scroller.scrollTop);
          wheel(-400);
        },
        "wheel down": () => {
          if (roomBelow < 500) return;
          wheeled = -400;
          wheel(400);
        },
        "drag the scrollbar": () => {
          fireEvent.pointerDown(scroller);
          scroller.scrollTop = Math.floor(
            next() * (scroller.scrollHeight - VIEW),
          );
          fireEvent.pointerUp(scroller);
        },
        "resize a row out of view": () => {
          resizeAway(pick([heights, resized]));
        },
        "resize a row out of view during a wheel": async () => {
          resizeAway(heights);
          const early = pick([true, false]);
          if (early) {
            fireEvent.wheel(scroller, { deltaY: -400 });
            await frame(1, check);
          }
          const { scrollTop } = scroller;
          scroller.scrollTop -= 400;
          wheeled = scrollTop - scroller.scrollTop;
          if (!early) fireEvent.wheel(scroller, { deltaY: -400 });
        },
        "load older rows": () => {
          const older = add(`older-${step}`, pick([1, 12, 120]));
          items = [...older, ...items];
          first -= older.length;
        },
        "add new rows": () => {
          items = [...items, ...add(`new-${step}`, 2)];
        },
        "drop the archive": () => {
          if (reader < archived) return;
          items = items.slice(archived);
          first = 1000;
        },
        "delete a row above": () => {
          if (reader < 1) return;
          const gone = Math.floor(next() * reader);
          items = items.filter((_, index) => index !== gone);
          if (gone < archived) first++;
        },
      };
      const edit = pick(Object.keys(edits));
      await edits[edit]();
      if (edit === "drag the scrollbar") {
        // Virtuoso renders nothing new until it has placed a prepend.
        await frame(2);
        continue;
      }
      update(items, first);
      await frame(pick([1, 1, 2, 6]), check);
    }
    expect(moves).toEqual([]);
  },
);
