import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { server } from "../../utils/mockServer";
import { act } from "react-dom/test-utils";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { applyChatEvent } from "../Chat/Thread/actions";
import type { AppStore } from "../../app/store";
import { resetAutomationStore } from "./automationStore";
import { ChatFeeds } from "./ChatFeeds";
import { clearFeedMediaCache } from "./feedMedia";
import { useChatAutomation } from "./useChatAutomation";

const CHAT = "11111111-2222-4333-8444-555555555555";
const config = {
  host: "ide" as const,
  lspPort: 8001,
  lspUrl: "http://127.0.0.1:8001",
  themeProps: {},
  apiKey: "key",
};
const PNG = "iVBORw0KGgo=";

type Json = Record<string, unknown>;

const item = (seq: number, extra: Json = {}): Json => ({
  seq,
  revision: 0,
  kind: "response",
  summary: `POST /api/pay → 503 (${seq})`,
  source_index: 0,
  data: { status: 503, method: "POST" },
  state: "complete",
  parts: [{ id: "still", state: "ready", m_type: "image/png", m_content: PNG }],
  repeats: 1,
  ...extra,
});

const feed = (extra: Json = {}): Json => ({
  id: "f1",
  name: "checkout-errors",
  state: "running",
  revision: 1,
  chat: "thread",
  model: "next",
  matched: 5,
  emitted: 3,
  dropped: 0,
  last_seq: 3,
  items: [item(1), item(2), item(3, { repeats: 3 })],
  ...extra,
});

const view = (feeds: Json[]) => ({
  desktop: { enabled: false, available: true },
  feeds,
});

function Harness({ chatId }: { chatId: string }) {
  const { snapshot } = useChatAutomation(chatId);
  const ids = (snapshot?.feeds ?? []).map((entry) => entry.id);
  return <ChatFeeds chatId={chatId} feedIds={ids} tail />;
}

let current: Json[] = [];
let posts: Json[] = [];
let mounted: AppStore | null = null;
let restoreObserver: (() => void) | null = null;

function serve(next: (body: Json) => Json[] | Response) {
  server.use(
    http.get("*/v1/chats/:id/automation", () =>
      HttpResponse.json(view(current)),
    ),
    http.post("*/v1/chats/:id/automation", async ({ request }) => {
      const body = (await request.json()) as Json;
      posts.push(body);
      const answer = next(body);
      if (answer instanceof Response) return answer;
      current = answer;
      return HttpResponse.json(view(current));
    }),
  );
}

function show(feeds: Json[]) {
  current = feeds;
  const result = render(<Harness chatId={CHAT} />, {
    preloadedState: { config },
  });
  mounted = result.store;
  return result;
}

beforeEach(() => {
  posts = [];
  serve(() => current);
});

afterEach(() => {
  restoreObserver?.();
  restoreObserver = null;
  if (mounted) resetAutomationStore(mounted);
  mounted = null;
  clearFeedMediaCache();
  vi.restoreAllMocks();
});

describe("live feed cards", () => {
  it("distinguishes an observation gap from an archive failure", async () => {
    show([
      feed({
        archive_warning: "Feed history could not be saved: disk full",
        last_gap: { reason: "navigation interrupted capture" },
      }),
    ]);
    const card = await screen.findByTestId("feed-card");
    expect(within(card).getByText(/not be saved: disk full/)).toBeVisible();
    expect(
      within(card).getByText("Last gap: navigation interrupted capture"),
    ).toBeVisible();
    expect(within(card).queryByText(/dropped under load/)).toBeNull();
  });

  it("shows a thread timeline with counts, repeats and foldable evidence", async () => {
    const { user } = show([feed({ dropped: 1 })]);
    const card = await screen.findByTestId("feed-card");
    expect(card).toHaveAttribute("data-feed-id", "f1");
    expect(card).toHaveAttribute("data-feed-name", "checkout-errors");
    expect(card).toHaveAttribute("data-feed-state", "running");
    expect(card).toHaveAttribute("data-feed-chat", "thread");
    expect(card).toHaveAttribute("data-feed-model", "next");
    expect(within(card).getByTestId("feed-counts")).toHaveTextContent(
      "5 matched · 3 shown · 1 dropped",
    );
    const items = within(card).getAllByTestId("feed-item");
    expect(items.map((row) => row.getAttribute("data-seq"))).toEqual([
      "1",
      "2",
      "3",
    ]);
    expect(items[2]).toHaveAttribute("data-repeats", "3");
    expect(within(items[2]).getByText("×3")).toBeVisible();
    const image = within(items[2]).getByRole("img");
    expect(image).toHaveAttribute("src", `data:image/png;base64,${PNG}`);
    for (const row of items) {
      expect(within(row).getByRole("img")).toHaveAttribute(
        "src",
        `data:image/png;base64,${PNG}`,
      );
    }
    expect(within(card).getAllByRole("img")).toHaveLength(3);
    expect(within(card).getByText(/dropped under load/)).toBeVisible();
    // A reader can fold any timeline entry; its evidence is no longer rendered.
    await user.click(within(items[0]).getByText("POST /api/pay → 503 (1)"));
    expect(within(items[0]).queryByRole("img")).not.toBeInTheDocument();
    expect(within(items[2]).getByRole("img")).toBeVisible();
  });

  it("presents latest as one replaceable sample and each as separate deliveries", async () => {
    show([
      feed({ id: "latest", name: "screen", chat: "latest" }),
      feed({ id: "each", name: "builds", chat: "each" }),
    ]);
    const cards = await screen.findAllByTestId("feed-card");
    const [latest, each] = cards;
    expect(within(latest).getAllByTestId("feed-item")).toHaveLength(1);
    expect(within(latest).getByTestId("feed-item")).toHaveAttribute(
      "data-seq",
      "3",
    );
    expect(within(each).getAllByTestId("feed-item")).toHaveLength(3);
    expect(within(each).getAllByRole("img")).toHaveLength(3);
  });

  it("pauses, resumes and stops through the shared snapshot", async () => {
    serve((body) => {
      const { op } = body;
      const state =
        op === "pause" ? "paused" : op === "resume" ? "running" : "ended";
      return [feed({ state })];
    });
    const { user } = show([feed()]);
    const card = await screen.findByTestId("feed-card");
    for (const name of ["Pause feed", "Stop feed"]) {
      const action = within(card).getByRole("button", { name });
      expect(action.textContent).toBe("");
      expect(action.querySelector("svg")).toBeInTheDocument();
    }
    await user.click(within(card).getByRole("button", { name: "Pause feed" }));
    await waitFor(() =>
      expect(card).toHaveAttribute("data-feed-state", "paused"),
    );
    const resume = within(card).getByRole("button", { name: "Resume feed" });
    expect(resume.textContent).toBe("");
    expect(resume.querySelector("svg")).toBeInTheDocument();
    await user.click(resume);
    await waitFor(() =>
      expect(card).toHaveAttribute("data-feed-state", "running"),
    );
    await user.click(within(card).getByRole("button", { name: "Stop feed" }));
    await waitFor(() =>
      expect(card).toHaveAttribute("data-feed-state", "ended"),
    );
    expect(
      within(card).queryByRole("button", { name: /feed$/ }),
    ).not.toBeInTheDocument();
    expect(within(card).getByText(/Ended\./)).toBeVisible();
    expect(posts).toEqual([
      { op: "pause", args: { id: "f1" } },
      { op: "resume", args: { id: "f1" } },
      { op: "stop", args: { id: "f1" } },
    ]);
  });

  it("changes agent delivery with an update control", async () => {
    serve((body) => [feed({ model: (body.args as Json).model })]);
    const { user } = show([feed()]);
    const card = await screen.findByTestId("feed-card");
    const delivery = within(card).getByRole("radiogroup", {
      name: "Agent delivery",
    });
    expect(
      within(delivery).getByRole("radio", { name: "Next request" }),
    ).toBeChecked();
    expect(delivery.textContent).toBe("");
    for (const name of ["Chat only", "Next request", "Wake agent"]) {
      const radio = within(delivery).getByRole("radio", { name });
      expect(radio.closest("label")?.querySelector("svg")).toBeInTheDocument();
    }
    await user.click(
      within(delivery).getByRole("radio", { name: "Wake agent" }),
    );
    await waitFor(() =>
      expect(card).toHaveAttribute("data-feed-model", "wake"),
    );
    expect(posts).toEqual([
      { op: "update", args: { id: "f1", model: "wake" } },
    ]);
  });

  it("never offers Wake for a feed kept out of chat", async () => {
    show([feed({ chat: "off" })]);
    const card = await screen.findByTestId("feed-card");
    const delivery = within(card).getByRole("radiogroup", {
      name: "Agent delivery",
    });
    expect(
      within(delivery).getByRole("radio", { name: "Next request" }),
    ).toBeChecked();
    expect(
      within(delivery).getByRole("radio", { name: "Chat only" }),
    ).toBeInTheDocument();
    expect(
      within(delivery).queryByRole("radio", { name: "Wake agent" }),
    ).not.toBeInTheDocument();
  });

  it("renders video, text, pending and failed evidence parts honestly", async () => {
    show([
      feed({
        chat: "latest",
        items: [
          item(7, {
            state: "partial",
            parts: [
              {
                id: "clip",
                state: "ready",
                m_type: "video/webm",
                m_content: "AAAA",
              },
              {
                id: "log",
                state: "ready",
                m_type: "text",
                m_content: "TypeError: boom",
              },
              { id: "replay", state: "collecting", m_type: "video/webm" },
              {
                id: "after",
                state: "failed",
                m_type: "video/webm",
                reason: "Source closed",
              },
            ],
          }),
        ],
      }),
    ]);
    const row = await screen.findByTestId("feed-item");
    expect(row).toHaveAttribute("data-item-state", "partial");
    const parts = within(row).getAllByTestId("feed-part");
    expect(parts.map((part) => part.getAttribute("data-part-state"))).toEqual([
      "ready",
      "ready",
      "collecting",
      "failed",
    ]);
    const video = parts[0].querySelector("video");
    expect(video?.getAttribute("src")).toMatch(
      /^(blob:|data:video\/webm;base64,AAAA)/,
    );
    expect(within(parts[1]).getByText("TypeError: boom")).toBeVisible();
    expect(within(parts[2]).getByText(/Collecting/)).toBeVisible();
    expect(within(parts[3]).getByText("Source closed")).toBeVisible();
    expect(within(row).getByText("Partial")).toBeVisible();
  });

  it("loads referenced media on demand with the chat credentials", async () => {
    const original = globalThis.IntersectionObserver;
    restoreObserver = () => {
      globalThis.IntersectionObserver = original;
    };
    globalThis.IntersectionObserver = class {
      constructor(private callback: IntersectionObserverCallback) {}
      observe() {
        this.callback(
          [{ isIntersecting: true } as IntersectionObserverEntry],
          this as unknown as IntersectionObserver,
        );
      }
      disconnect = () => undefined;
    } as unknown as typeof IntersectionObserver;
    const created = vi.fn((media: Blob | MediaSource) =>
      media instanceof Blob ? `blob:${media.type}` : "blob:source",
    );
    const revoked = vi.fn();
    vi.spyOn(URL, "createObjectURL").mockImplementation(created);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(revoked);
    const media: { id: string | null; auth: string | null }[] = [];
    server.use(
      http.get("*/v1/chats/:id/automation", ({ request }) => {
        const id = new URL(request.url).searchParams.get("media_id");
        if (!id) return HttpResponse.json(view(current));
        media.push({ id, auth: request.headers.get("Authorization") });
        return new HttpResponse(new Uint8Array([1, 2]), {
          headers: {
            "Content-Type": id === "m-clip" ? "video/webm" : "image/png",
          },
        });
      }),
    );
    const { user, unmount } = show([
      feed({
        chat: "latest",
        items: [
          item(4, {
            parts: [
              {
                id: "still",
                state: "ready",
                m_type: "image/png",
                media_id: "m-still",
              },
              {
                id: "clip",
                state: "ready",
                m_type: "video/webm",
                media_id: "m-clip",
              },
            ],
          }),
        ],
      }),
    ]);
    const row = await screen.findByTestId("feed-item");
    expect(await within(row).findByRole("img")).toHaveAttribute(
      "src",
      "blob:image/png",
    );
    expect(media).toEqual([{ id: "m-still", auth: "Bearer key" }]);
    const load = within(row).getByRole("button", { name: "Load clip" });
    expect(load.textContent).toBe("");
    expect(load.querySelector("svg")).toBeInTheDocument();
    await user.click(load);
    await waitFor(() =>
      expect(row.querySelector("video")).toHaveAttribute(
        "src",
        "blob:video/webm",
      ),
    );
    expect(media.map((entry) => entry.id)).toEqual(["m-still", "m-clip"]);
    unmount();
    expect(revoked).toHaveBeenCalledWith("blob:image/png");
    expect(revoked).toHaveBeenCalledWith("blob:video/webm");
  });

  it("keeps the last known state visible while a refresh fails, then recovers", async () => {
    let fail = false;
    server.use(
      http.get("*/v1/chats/:id/automation", () =>
        fail
          ? HttpResponse.json({ detail: "engine restarting" }, { status: 503 })
          : HttpResponse.json(view(current)),
      ),
    );
    const { store, user } = show([feed()]);
    const card = await screen.findByTestId("feed-card");
    fail = true;
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: CHAT,
          seq: "1",
          type: "feed_updated",
          id: "f1",
        }),
      );
    });
    expect(await within(card).findByText(/engine restarting/)).toBeVisible();
    expect(within(card).getAllByTestId("feed-item")).toHaveLength(3);
    fail = false;
    const retry = within(card).getByRole("button", { name: "Retry" });
    expect(retry.textContent).toBe("");
    expect(retry.querySelector("svg")).toBeInTheDocument();
    await user.click(retry);
    await waitFor(() =>
      expect(
        within(card).queryByText(/engine restarting/),
      ).not.toBeInTheDocument(),
    );
  });
});
