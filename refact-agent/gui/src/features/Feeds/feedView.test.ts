import { describe, expect, it } from "vitest";
import { parseFeed, type AutomationFeed } from "./automation";
import { controlsPatch, isControlDirty } from "./controls";
import { partView } from "./feedMedia";
import {
  feedCountsText,
  omittedItems,
  placeFeeds,
  rowToolCallIds,
  samePlacement,
  visibleItems,
} from "./feedView";

function feed(id: string, extra: Record<string, unknown> = {}): AutomationFeed {
  const parsed = parseFeed({ id, name: id, items: [], ...extra });
  if (!parsed) throw new Error("invalid feed");
  return parsed;
}

const assistant = (key: string, ids: string[]) => ({
  key,
  type: "assistant",
  item: {
    type: "assistant",
    key,
    message: { tool_calls: ids.map((id) => ({ id })) },
  },
});

describe("placeFeeds", () => {
  it("anchors each feed once to the last row rendering its tool call and keeps the rest at the tail", () => {
    const owner = {
      type: "assistant",
      message: { tool_calls: [{ id: "call-2" }] },
    };
    const rows = [
      assistant("a1", ["call-1"]),
      {
        key: "run",
        item: { type: "tool_run", members: [owner], owners: [{ owner }] },
      },
      assistant("a3", ["call-1"]),
      { key: "archived-placeholder", item: undefined },
    ];
    const feeds = [
      feed("one", { tool_call_id: "call-1" }),
      feed("two", { tool_call_id: "call-2" }),
      feed("lost", { tool_call_id: "missing" }),
      feed("plain"),
    ];
    const placed = placeFeeds(feeds, rows);
    expect([...placed.byRow.entries()]).toEqual([
      ["a3", ["one"]],
      ["run", ["two"]],
    ]);
    expect(placed.tail).toEqual(["lost", "plain"]);
    // Item updates keep the placement, so transcript rows need not re-render.
    const again = placeFeeds(
      feeds.map((entry) => ({ ...entry, matched: entry.matched + 1 })),
      rows,
    );
    expect(samePlacement(placed, again)).toBe(true);
    expect(samePlacement(placed, placeFeeds(feeds.slice(1), rows))).toBe(false);
    expect(rowToolCallIds(rows[1].item as never)).toEqual(["call-2", "call-2"]);
  });
});

describe("feed presentation", () => {
  const items = [1, 2, 3].map((seq) => ({
    seq,
    revision: 0,
    kind: "k",
    summary: `s${seq}`,
  }));

  it("shows one sample for latest and the timeline otherwise, with honest counts", () => {
    const latest = feed("f", {
      chat: "latest",
      items,
      emitted: 9,
      matched: 12,
      dropped: 0,
    });
    expect(visibleItems(latest).map((i) => i.seq)).toEqual([3]);
    expect(omittedItems(latest)).toBe(0);
    const thread = feed("f", {
      chat: "thread",
      items,
      emitted: 9,
      matched: 12,
      dropped: 2,
    });
    expect(visibleItems(thread).map((i) => i.seq)).toEqual([1, 2, 3]);
    expect(omittedItems(thread)).toBe(6);
    expect(feedCountsText(thread)).toBe("12 matched · 9 shown · 2 dropped");
    expect(feedCountsText(latest)).toBe("12 matched · 9 shown");
  });

  it("describes inline, referenced, pending and failed parts", () => {
    expect(
      partView({
        id: "a",
        state: "ready",
        m_type: "image/png",
        m_content: "AA==",
      }),
    ).toEqual({
      kind: "image",
      inline: "AA==",
      mime: "image/png",
    });
    expect(
      partView({
        id: "b",
        state: "ready",
        m_type: "video/webm",
        media_id: "m1",
      }),
    ).toEqual({
      kind: "video",
      mediaId: "m1",
      mime: "video/webm",
    });
    expect(
      partView({ id: "c", state: "ready", m_type: "text", m_content: "hello" }),
    ).toEqual({
      kind: "text",
      text: "hello",
    });
    expect(
      partView({ id: "d", state: "collecting", m_type: "video/webm" }),
    ).toEqual({
      kind: "pending",
    });
    expect(
      partView({
        id: "e",
        state: "failed",
        m_type: "video/webm",
        reason: "Encoder unavailable",
      }),
    ).toEqual({ kind: "unavailable", reason: "Encoder unavailable" });
  });
});

describe("controlsPatch", () => {
  const controls = { branch: "all", limit: 5, dry: true, tags: ["a"] };

  it("keeps each control's JSON type and sends only changes", () => {
    expect(
      controlsPatch(controls, {
        branch: "main",
        limit: "7",
        dry: true,
        tags: '["a","b"]',
      }),
    ).toEqual({ patch: { branch: "main", limit: 7, tags: ["a", "b"] } });
    expect(controlsPatch(controls, { branch: "all", limit: "5" })).toEqual({
      patch: {},
    });
    expect(isControlDirty(5, "5")).toBe(false);
    expect(isControlDirty(true, false)).toBe(true);
  });

  it("refuses values that do not fit the control", () => {
    expect(controlsPatch(controls, { limit: "many" })).toEqual({
      error: "limit must be a number.",
    });
    expect(controlsPatch(controls, { tags: "[" })).toEqual({
      error: "tags must be valid JSON.",
    });
  });
});
