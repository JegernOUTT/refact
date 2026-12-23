import { fireEvent, screen } from "@testing-library/react";
import { afterEach, describe, expect, test, vi } from "vitest";
import { render } from "../../../utils/test-utils";
import { VirtualizedChatList } from "../VirtualizedChatList";
import { TranscriptItem } from "./TranscriptItem";
import {
  RESTORE_FRAME_COUNT,
  RESTORE_MAX_MS,
  captureScrollAnchor,
  findAnchorTarget,
  moveScrollAnchor,
  restoreScrollAnchor,
  scheduleScrollAnchorRestore,
} from "../useChatScrollAnchor";

type VirtuosoCall = { totalListHeightChanged?: (height: number) => void };

function virtuosoCalls(): VirtuosoCall[] {
  return (
    ((globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ as
      | VirtuosoCall[]
      | undefined) ?? []
  );
}

function rect(top: number, height = 32): DOMRect {
  return {
    x: 0,
    y: top,
    width: 320,
    height,
    top,
    right: 320,
    bottom: top + height,
    left: 0,
    toJSON: () => ({}),
  };
}

function makeScroller(scrollTop: number) {
  const scroller = document.createElement("div");
  Object.defineProperties(scroller, {
    scrollTop: { configurable: true, value: scrollTop, writable: true },
    clientHeight: { configurable: true, value: 300 },
    scrollHeight: { configurable: true, value: 900 },
  });
  scroller.getBoundingClientRect = () => rect(0, 300);
  document.body.append(scroller);
  return scroller;
}

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

describe("transcript anchoring", () => {
  test("anchors to the trigger element even near the bottom", () => {
    const scroller = makeScroller(600);
    const item = document.createElement("div");
    item.dataset.chatScrollAnchorItem = "true";
    item.dataset.chatScrollAnchorKey = "k";
    const trigger = document.createElement("button");
    item.append(trigger);
    scroller.append(item);
    item.getBoundingClientRect = () => rect(200, 80);
    trigger.getBoundingClientRect = () => rect(240);

    expect(captureScrollAnchor(scroller)).toBeNull();
    const snapshot = captureScrollAnchor(scroller, trigger);
    expect(snapshot?.element).toBe(trigger);
    expect(snapshot?.topOffset).toBe(240);
    expect(snapshot?.fallback).toEqual({ key: "k", topOffset: 200 });
  });

  describe("with a fenced block in the middle of the screen", () => {
    const reply = (intro: DOMRect, code: DOMRect, outro: DOMRect) => {
      const scroller = makeScroller(500);
      const row = document.createElement("div");
      row.dataset.chatScrollAnchorItem = "true";
      row.dataset.chatScrollAnchorKey = "reply";
      const prose = document.createElement("div");
      prose.dataset.assistantProse = "";
      const markdown = document.createElement("div");
      const blocks = [
        { tag: "p", box: intro },
        { tag: "div", box: code },
        { tag: "p", box: outro },
      ].map(({ tag, box }) => {
        const block = markdown.appendChild(document.createElement(tag));
        block.textContent = `${tag} at ${box.top}`;
        block.getBoundingClientRect = () => box;
        return block;
      });
      prose.append(markdown);
      row.append(prose);
      scroller.append(row);
      row.getBoundingClientRect = () => rect(-400, 1200);
      const snapshot = captureScrollAnchor(scroller, undefined, true);
      if (!snapshot) throw new Error("Missing anchor");
      return { scroller, blocks, snapshot };
    };

    test("holds the nearest text on screen, which cannot be redrawn", () => {
      const below = reply(rect(10, 40), rect(60, 140), rect(210, 40));
      expect(below.snapshot.element).toBe(below.blocks[2]);
      const above = reply(rect(40, 40), rect(100, 170), rect(280, 40));
      expect(above.snapshot.element).toBe(above.blocks[0]);
    });

    test("follows the block through a redraw when no text is on screen", () => {
      const { scroller, blocks, snapshot } = reply(
        rect(-80, 40),
        rect(100, 400),
        rect(520, 40),
      );
      expect(snapshot.element).toBe(blocks[1]);

      // The finished reply draws the fenced block as a diagram, 60px lower.
      const diagram = document.createElement("div");
      diagram.getBoundingClientRect = () => rect(160, 500);
      blocks[1].replaceWith(diagram);
      expect(restoreScrollAnchor(scroller, snapshot)).toBe(true);
      expect(scroller.scrollTop).toBe(560);
      expect(snapshot.element).toBe(diagram);
    });

    test("keeps a drawing on screen when it is much shorter than its source", () => {
      const { scroller, blocks, snapshot } = reply(
        rect(-160, 40),
        rect(-100, 1000),
        rect(920, 40),
      );
      const diagram = document.createElement("div");
      let height = 120;
      diagram.getBoundingClientRect = () =>
        rect(400 - scroller.scrollTop, height);
      blocks[1].replaceWith(diagram);
      expect(restoreScrollAnchor(scroller, snapshot)).toBe(true);
      expect(diagram.getBoundingClientRect().bottom).toBe(150);

      // Its placeholder and its final size can differ.
      height = 60;
      restoreScrollAnchor(scroller, snapshot);
      expect(diagram.getBoundingClientRect().bottom).toBe(150);
      height = 1000;
      restoreScrollAnchor(scroller, snapshot);
      expect(diagram.getBoundingClientRect().top).toBe(-100);
    });

    test("leaves a drawing where the reader has scrolled it since", () => {
      const { scroller, blocks, snapshot } = reply(
        rect(-160, 40),
        rect(-100, 1000),
        rect(920, 40),
      );
      const diagram = document.createElement("div");
      diagram.getBoundingClientRect = () => rect(400 - scroller.scrollTop, 120);
      blocks[1].replaceWith(diagram);
      const target = findAnchorTarget(scroller, snapshot);
      if (!target) throw new Error("Missing drawing");
      expect(target.topOffset).toBe(30);
      const moved = moveScrollAnchor(snapshot, target, -80);
      expect(findAnchorTarget(scroller, moved)?.topOffset).toBe(-50);
    });
  });

  test.each([
    { reply: "a table after an intro", intro: true },
    { reply: "nothing but a table", intro: false },
  ])(
    "holds the row being read when a reply with $reply is redrawn",
    (reply) => {
      const table = (heights: number[]) => {
        const region = document.createElement("div");
        const element = region.appendChild(document.createElement("table"));
        const body = element.appendChild(document.createElement("tbody"));
        let top = 60;
        region.getBoundingClientRect = () => rect(60, 240);
        const rows = heights.map((height) => {
          const row = body.appendChild(document.createElement("tr"));
          const at = top;
          row.getBoundingClientRect = () => rect(at, height);
          top += height;
          return row;
        });
        return { region, rows };
      };
      const scroller = makeScroller(500);
      const row = document.createElement("div");
      row.dataset.chatScrollAnchorItem = "true";
      row.dataset.chatScrollAnchorKey = "reply";
      const prose = row.appendChild(document.createElement("div"));
      prose.dataset.assistantProse = "";
      const markdown = prose.appendChild(document.createElement("div"));
      if (reply.intro) {
        const intro = markdown.appendChild(document.createElement("p"));
        intro.getBoundingClientRect = () => rect(20, 40);
      }
      const plain = table([80, 80, 80]);
      markdown.append(plain.region);
      scroller.append(row);
      row.getBoundingClientRect = () => rect(-400, 1200);

      const snapshot = captureScrollAnchor(scroller, undefined, true);
      if (!snapshot) throw new Error("Missing anchor");
      expect(snapshot.element).toBe(plain.rows[1]);

      // A committed table reserves room for its controls, so a row above wraps.
      const committed = table([100, 80, 80]);
      plain.region.replaceWith(committed.region);
      expect(restoreScrollAnchor(scroller, snapshot)).toBe(true);
      expect(scroller.scrollTop).toBe(520);
      expect(snapshot.element).toBe(committed.rows[1]);
    },
  );

  test("restores until transitionend after the frame window", () => {
    vi.useFakeTimers({ toFake: ["requestAnimationFrame", "setTimeout"] });
    const scroller = makeScroller(600);
    const trigger = document.createElement("button");
    const settle = document.createElement("div");
    scroller.append(trigger, settle);
    let top = 240;
    trigger.getBoundingClientRect = () => rect(top);
    const snapshot = captureScrollAnchor(scroller, trigger);
    if (!snapshot) throw new Error("expected snapshot");
    const onDone = vi.fn();
    scheduleScrollAnchorRestore(scroller, snapshot, undefined, {
      settleElement: () => settle,
      onDone,
    });

    for (let i = 0; i < RESTORE_FRAME_COUNT + 5; i += 1) {
      vi.advanceTimersToNextFrame();
    }
    expect(onDone).not.toHaveBeenCalled();
    top = 140;
    vi.advanceTimersToNextFrame();
    expect(scroller.scrollTop).toBe(500);
    top = 240;
    settle.dispatchEvent(new Event("transitionend", { bubbles: true }));
    expect(onDone).toHaveBeenCalledTimes(1);
  });

  test("ends the restore window by timeout when frames are throttled", () => {
    vi.useFakeTimers({ toFake: ["requestAnimationFrame", "setTimeout"] });
    const scroller = makeScroller(600);
    const trigger = document.createElement("button");
    scroller.append(trigger);
    trigger.getBoundingClientRect = () => rect(240);
    const snapshot = captureScrollAnchor(scroller, trigger);
    if (!snapshot) throw new Error("expected snapshot");
    const onDone = vi.fn();
    scheduleScrollAnchorRestore(scroller, snapshot, undefined, {
      settleElement: () => null,
      onDone,
    });
    vi.advanceTimersByTime(RESTORE_MAX_MS);
    expect(onDone).toHaveBeenCalledTimes(1);
  });

  test("suspends pin-to-bottom while a user toggle is in progress", () => {
    (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation(() => 1);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(
      rect(0, 768),
    );
    render(
      <div>
        <VirtualizedChatList
          isStreaming
          items={[{ key: "a" }]}
          renderItem={() => <TranscriptItem output="out" verb="Read" />}
        />
      </div>,
    );
    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    Object.defineProperty(scroller, "scrollHeight", {
      configurable: true,
      value: 2000,
    });
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      value: 500,
      writable: true,
    });
    fireEvent.click(screen.getByTestId("transcript-row"));
    virtuosoCalls().at(-1)?.totalListHeightChanged?.(2000);
    expect(scroller.scrollTop).not.toBe(2000);
  });
});
