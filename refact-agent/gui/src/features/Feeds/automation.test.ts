import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { server } from "../../utils/mockServer";
import { decodeChatThreadEvent } from "../../services/refact/chatSubscription";
import {
  AutomationRequestError,
  feedIsLive,
  fetchAutomation,
  fetchAutomationMedia,
  parseAutomation,
  postAutomation,
} from "./automation";

const conn = {
  host: "ide" as const,
  lspPort: 8001,
  lspUrl: "http://127.0.0.1:8001",
  apiKey: "secret",
};

const item = (seq: number, revision: number, extra = {}) => ({
  feed_id: "f1",
  seq,
  revision,
  kind: "response",
  summary: `POST /api/pay → 50${seq}`,
  source_index: 0,
  data: { status: 503 },
  state: "open",
  parts: [
    { id: "still", state: "ready", m_type: "image/png", m_content: "AA==" },
  ],
  repeats: 1,
  ...extra,
});

const snapshot = {
  desktop: { enabled: false, available: true },
  feeds: [
    {
      id: "f1",
      name: "checkout-errors",
      state: "running",
      revision: 1,
      chat: "thread",
      model: "wake",
      matched: 3,
      emitted: 2,
      dropped: 1,
      last_seq: 2,
      caller: { tool_call_id: "call-1" },
      future_field: { kept: true },
      items: [
        item(2, 0),
        item(1, 1),
        item(2, 3, { state: "complete" }),
        { seq: -1 },
      ],
    },
    { id: "", name: "invalid" },
    { id: "f1", name: "duplicate" },
  ],
  progress: {
    run_id: "r1",
    label: "Review builds",
    done: 3,
    total: null,
    controls: { branch: "all" },
  },
};

describe("parseAutomation", () => {
  it("keeps valid feeds, normalizes callers and keeps the newest item revision", () => {
    const parsed = parseAutomation(snapshot);
    expect(parsed).not.toBeNull();
    const feeds = parsed?.feeds ?? [];
    expect(feeds.map((feed) => feed.id)).toEqual(["f1"]);
    const [feed] = feeds;
    expect(feed.tool_call_id).toBe("call-1");
    expect(feed.future_field).toEqual({ kept: true });
    expect(
      feed.items.map((entry) => [entry.seq, entry.revision, entry.state]),
    ).toEqual([
      [1, 1, "open"],
      [2, 3, "complete"],
    ]);
    expect(feed.items[0].parts[0]).toMatchObject({
      id: "still",
      m_type: "image/png",
    });
    expect(parsed?.progress).toEqual({
      run_id: "r1",
      label: "Review builds",
      done: 3,
      total: null,
      controls: { branch: "all" },
    });
  });

  it("rejects responses without a desktop status and drops malformed progress", () => {
    expect(parseAutomation({ feeds: [] })).toBeNull();
    expect(
      parseAutomation({ desktop: { enabled: "yes", available: true } }),
    ).toBeNull();
    expect(
      parseAutomation({
        desktop: { enabled: false, available: false },
        feeds: {},
      }),
    ).toBeNull();
    const parsed = parseAutomation({
      desktop: { enabled: false, available: false, reason: "No display" },
      progress: { label: "x", done: -1 },
    });
    expect(parsed).toEqual({
      desktop: { enabled: false, available: false, reason: "No display" },
      feeds: [],
    });
  });

  it("treats only ended feeds as terminal", () => {
    for (const state of ["arming", "running", "paused", "ending"])
      expect(feedIsLive({ state })).toBe(true);
    expect(feedIsLive({ state: "ended" })).toBe(false);
  });
});

describe("feed_updated events", () => {
  it("decodes a refetch signal, including the empty all-feeds id", () => {
    for (const id of ["", "f1"]) {
      expect(
        decodeChatThreadEvent(
          { chat_id: "c", seq: "4", type: "feed_updated", id },
          "c",
          "delta",
        )?.envelope,
      ).toEqual({ chat_id: "c", seq: "4", type: "feed_updated", id });
    }
    expect(
      decodeChatThreadEvent(
        { chat_id: "c", seq: "4", type: "feed_updated" },
        "c",
        "delta",
      ),
    ).toBeNull();
  });
});

describe("automation requests", () => {
  it("reads the snapshot with the bearer key and sends controls as {op,args}", async () => {
    const seen: { method: string; auth: string | null; body?: unknown }[] = [];
    server.use(
      http.get("*/v1/chats/:id/automation", ({ request, params }) => {
        expect(params.id).toBe("chat/1");
        seen.push({
          method: "GET",
          auth: request.headers.get("Authorization"),
        });
        return HttpResponse.json(snapshot);
      }),
      http.post("*/v1/chats/:id/automation", async ({ request }) => {
        seen.push({
          method: "POST",
          auth: request.headers.get("Authorization"),
          body: await request.json(),
        });
        return HttpResponse.json({
          ...snapshot,
          desktop: { enabled: true, available: true },
        });
      }),
    );
    expect((await fetchAutomation(conn, "chat/1")).feeds).toHaveLength(1);
    const after = await postAutomation(conn, "chat/1", "pause", { id: "f1" });
    expect(after.desktop.enabled).toBe(true);
    expect(seen).toEqual([
      { method: "GET", auth: "Bearer secret" },
      {
        method: "POST",
        auth: "Bearer secret",
        body: { op: "pause", args: { id: "f1" } },
      },
    ]);
  });

  it("surfaces the engine's refusal detail with its status", async () => {
    server.use(
      http.post("*/v1/chats/:id/automation", () =>
        HttpResponse.json(
          { detail: "Unknown workflow control: speed" },
          { status: 409 },
        ),
      ),
      http.get("*/v1/chats/:id/automation", () =>
        HttpResponse.json({ nope: true }),
      ),
    );
    const refused = await postAutomation(conn, "c", "steer", {
      controls: { speed: 2 },
    }).catch((error: unknown) => error);
    expect(refused).toBeInstanceOf(AutomationRequestError);
    expect(refused).toMatchObject({
      status: 409,
      message: "Unknown workflow control: speed",
    });
    await expect(fetchAutomation(conn, "c")).rejects.toThrow(
      "The engine returned an invalid automation status.",
    );
  });

  it("loads referenced media and refuses another media type or expired bytes", async () => {
    server.use(
      http.get("*/v1/chats/:id/automation", ({ request }) => {
        const id = new URL(request.url).searchParams.get("media_id");
        expect(request.headers.get("Authorization")).toBe("Bearer secret");
        if (id === "gone") return new HttpResponse(null, { status: 410 });
        return new HttpResponse(new Uint8Array([1, 2, 3]), {
          headers: {
            "Content-Type": id === "clip" ? "video/webm" : "image/png",
          },
        });
      }),
    );
    const blob = await fetchAutomationMedia(conn, "c", "still", "image");
    expect(blob.size).toBe(3);
    expect(blob.type).toBe("image/png");
    await expect(
      fetchAutomationMedia(conn, "c", "clip", "image"),
    ).rejects.toThrow("unexpected type");
    await expect(
      fetchAutomationMedia(conn, "c", "gone", "video"),
    ).rejects.toMatchObject({
      status: 410,
      message: "This media has expired or is no longer available.",
    });
  });
});
