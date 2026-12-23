import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { act as testingAct, renderHook } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { Provider } from "react-redux";
import type { PropsWithChildren } from "react";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { setUpStore } from "../../app/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { selectMessagesById } from "../../features/Chat/Thread/selectors";
import { updateConfig } from "../../features/Config/configSlice";
import { server } from "../../utils/mockServer";
import { createDefaultChatState, waitFor } from "../../utils/test-utils";
import { useChatHistoryWindow } from "./LoadChatHistory";
import { buildDisplayItems } from "./ChatContentDisplayItems";
import { groupToolRuns, type DisplayItemToolRun } from "./toolRunGroups";
import {
  destinations,
  locate,
  locationOf,
  trajectoryIndex,
} from "./trajectoryIndex";
import { indexResults } from "./ArchivedResults";
import type { ChatMessages } from "../../services/refact/types";

const act = testingAct as typeof domAct;

const message = (id: string) => ({
  role: "user" as const,
  message_id: id,
  content: id,
});
const estimateHeight = () => 75;

function setup(
  start: number,
  recentCount = 1,
  firstRun?: DisplayItemToolRun,
  restoreIndex?: number,
  held?: ReadonlySet<string>,
  sessionKey?: string,
) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const recent = Array.from({ length: recentCount }, (_, i) =>
    message(i ? `recent-${i}` : "recent"),
  );
  chat.threads[chatId].history = { start, revision: "chat-rev" };
  chat.threads[chatId].thread.messages = recent;
  const store = setUpStore({
    chat,
    config: { host: "vscode", lspPort: 8001, themeProps: {} },
  });
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  type Props = {
    trace: boolean;
    held?: ReadonlySet<string>;
    restore?: number;
    returning?: boolean;
  };
  return {
    chatId,
    store,
    recent,
    ...renderHook(
      ({ trace, held, restore = restoreIndex, returning }: Props) =>
        useChatHistoryWindow(
          chatId,
          recent,
          estimateHeight,
          trace,
          false,
          firstRun,
          restore,
          sessionKey,
          held,
          returning,
        ),
      {
        initialProps: { trace: false, held } as Props,
        wrapper,
      },
    ),
  };
}

function changeRevision(store: ReturnType<typeof setUpStore>, chatId: string) {
  act(() => {
    store.dispatch(
      applyChatEvent({
        chat_id: chatId,
        seq: "3",
        type: "message_updated",
        message_id: "recent",
        message: message("recent"),
        history_revision: "fresh",
      }),
    );
  });
}

function moveWindow(
  store: ReturnType<typeof setUpStore>,
  chatId: string,
  start: number,
) {
  act(() => {
    store.dispatch(
      applyChatEvent({
        ...chatSnapshot(chatId, "9"),
        messages: [message("recent")],
        history: { start, revision: "moved" },
      }),
    );
  });
}

// Serves message N as `mN`, in pages of `size`.
function servePages(
  size: number,
  at: (index: number) => ChatMessages[number] = (index) => message(`m${index}`),
) {
  const requests: number[] = [];
  server.use(
    http.get("*/v1/chats/:chatId/history", ({ request }) => {
      const query = new URL(request.url).searchParams;
      const before = Number(query.get("before"));
      const start = before - size;
      requests.push(before);
      return HttpResponse.json({
        start,
        revision: query.get("revision"),
        messages: Array.from({ length: size }, (_, i) => at(start + i)),
      });
    }),
  );
  return requests;
}

async function loadPages(
  result: { current: ReturnType<typeof useChatHistoryWindow> },
  size: number,
  pages: number,
) {
  for (let page = 1; page <= pages; page++) {
    act(() => result.current.onStartReached());
    await waitFor(() =>
      expect(result.current.archivedRows).toHaveLength(page * size),
    );
  }
}

describe("automatic chat history pagination", () => {
  it("joins context and error pages to recent work and indexes the hidden diagnostics", async () => {
    const firstRun = groupToolRuns(
      buildDisplayItems(
        [
          {
            role: "context_file",
            message_id: "ctx",
            content: [
              {
                file_name: "example.ts",
                line1: 1,
                line2: 2,
                file_content: "body",
              },
            ],
          },
        ],
        false,
      ),
      [],
      300,
    )[0];
    if (firstRun.type !== "tool_run") throw new Error("missing run");
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const before = Number(new URL(request.url).searchParams.get("before"));
        const messages =
          before === 300
            ? [
                {
                  role: "error",
                  message_id: "bad",
                  content: "Connection refused",
                },
                {
                  role: "error",
                  message_id: "more",
                  content: "",
                  deferred_output: true,
                },
              ]
            : [
                ...Array.from({ length: 20 }, (_, i) => message(`u${i}`)),
                {
                  role: "context_file",
                  message_id: "earlier",
                  content: [],
                  deferred_output: true,
                },
              ];
        return HttpResponse.json({
          start: before - messages.length,
          revision: "chat-rev",
          messages,
        });
      }),
    );
    const { result, chatId, rerender } = setup(300, 32, firstRun);
    act(() => result.current.onStartReached());
    await waitFor(() =>
      expect(result.current.joined?.members.map((m) => m.key)).toEqual([
        "earlier",
        "bad",
        "more",
        "ctx",
      ]),
    );
    const joined = result.current.joined;
    if (!joined) throw new Error("missing run");
    const { entries } = trajectoryIndex([joined], chatId, indexResults([]));
    expect(
      destinations(entries, "issues", "").map((e) => e.location.messageIndex),
    ).toEqual([-2, -1]);
    expect(destinations(entries, "issues", "refused")[0].location.rowKey).toBe(
      firstRun.key,
    );
    expect(
      destinations(entries, "all", "example.ts")[0].location.messageIndex,
    ).toBe(0);
    rerender({ trace: true });
    expect(result.current.archivedRows).toHaveLength(23);
  });

  it("joins archive pages to the live edge without offset or result collisions, even for repeated call IDs", async () => {
    const work = (name: string, failed = false): ChatMessages => [
      {
        role: "assistant",
        content: "",
        tool_calls: [
          {
            id: "reused",
            index: 0,
            function: { name: "cat", arguments: "{}" },
          },
        ],
      },
      {
        role: "tool",
        tool_call_id: "reused",
        content: name,
        tool_failed: failed,
      },
    ];
    const recent = work("recent-output");
    const firstRun = groupToolRuns(
      buildDisplayItems(
        [...recent, { role: "assistant", content: "Done" }],
        false,
      ),
      [],
      300,
    )[0];
    if (firstRun.type !== "tool_run") throw new Error("missing run");
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        const before = Number(query.get("before"));
        const revision = query.get("revision");
        requests.push(before);
        const messages =
          before === 300
            ? work(`newer-${revision}`)
            : [
                ...Array.from({ length: 40 }, (_, i) => message(`turn-${i}`)),
                ...work(`earlier-${revision}`, true),
              ];
        return HttpResponse.json({
          start: before - messages.length,
          revision,
          messages,
        });
      }),
    );
    const { result, rerender, store, chatId } = setup(300, 32, firstRun);
    const origin = result.current.firstItemIndex;
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.joined?.owners).toHaveLength(3));
    const joined = result.current.joined;
    if (!joined) throw new Error("Expected merged page");
    expect(joined.key).toBe(firstRun.key);
    expect(result.current.firstItemIndex).toBe(origin - 40);
    expect(
      joined.members.map((item) => locationOf(joined, item).messageIndex),
    ).toEqual([-4, -2, 0]);
    expect(new Set(joined.members.map((item) => item.key)).size).toBe(3);
    const { entries } = trajectoryIndex(
      [joined],
      chatId,
      indexResults(recent),
      { pauses: [{ tool_call_id: "reused" }] },
    );
    expect(
      destinations(entries, "issues", "").map(
        (item) => item.location.messageIndex,
      ),
    ).toEqual([-4, 0]);
    const [hit] = destinations(entries, "tools", "earlier-chat-rev");
    expect(hit.location.messageIndex).toBe(-4);
    expect(destinations(entries, "tools", "recent-output")).toHaveLength(1);
    rerender({ trace: true });
    expect(result.current.joined).toBeUndefined();
    expect(result.current.archivedRows).toHaveLength(44);
    expect(locate(result.current.archivedRows, hit.location)?.index).toBe(40);
    rerender({ trace: false });
    expect(requests).toEqual([300, 298]);
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 90,
        endIndex: origin + 100,
      }),
    );
    expect(result.current.joined?.members).toHaveLength(3);
    expect(result.current.firstItemIndex).toBe(origin - 40);
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin,
        endIndex: origin + 3,
      }),
    );
    await waitFor(() => expect(result.current.joined?.members).toHaveLength(3));
    expect(requests).toEqual([300, 298]);
    changeRevision(store, chatId);
    expect(result.current.joined).toBeUndefined();
    await waitFor(() => expect(result.current.joined?.members).toHaveLength(3));
    expect(
      result.current.joined?.owners[0].owner.archivedResults?.get("reused")
        ?.content,
    ).toBe("earlier-fresh");
  });

  it("finishes an already requested page when the reader reverses, without starting another", async () => {
    let release: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", async ({ request }) => {
        const before = Number(new URL(request.url).searchParams.get("before"));
        requests.push(before);
        await gate;
        return HttpResponse.json({
          start: before - 24,
          revision: "chat-rev",
          messages: Array.from({ length: 24 }, (_, i) =>
            message(`row-${before}-${i}`),
          ),
        });
      }),
    );
    const { result } = setup(300, 80);
    const origin = result.current.firstItemIndex;
    act(() => result.current.onStartReached());
    await waitFor(() => expect(requests).toEqual([300]));
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 65,
        endIndex: origin + 79,
      }),
    );
    release?.();
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(24));
    expect(result.current.archivedRows[0].item?.key).toBe("row-300-0");
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin - 8,
        endIndex: origin - 1,
      }),
    );
    expect(requests).toEqual([300]);
  });

  it("bounds speculative prefetch for a collapsed turn, then automatically continues at the visible edge", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const before = Number(new URL(request.url).searchParams.get("before"));
        requests++;
        const messages =
          requests <= 8
            ? [
                {
                  role: "compression_report",
                  message_id: `c-${before}`,
                  deferred_output: true,
                  content: "",
                },
              ]
            : Array.from({ length: 40 }, (_, i) => message(`turn-${i}`));
        return HttpResponse.json({
          start: before - messages.length,
          revision: "chat-rev",
          messages,
        });
      }),
    );
    const { result } = setup(100000, 32);
    act(() => result.current.onStartReached());
    await waitFor(() => {
      const item = result.current.archivedRows[0]?.item;
      expect(item?.type === "tool_run" && item.members.length).toBe(8);
    });
    expect(requests).toBe(8);
    expect(result.current.archivedRows).toHaveLength(1);
    const newest = result.current.archivedRows[0];
    expect(newest.item?.type === "tool_run" && newest.item.members.length).toBe(
      8,
    );
    act(() => result.current.onHistoryEdge(true));
    expect(result.current.loadingOlder).toBe(true);
    act(() => result.current.onHistoryEdge(false));
    expect(result.current.loadingOlder).toBe(false);
    act(() => result.current.onHistoryEdge(true));
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(41));
    expect(result.current.archivedRows.at(-1)?.key).toBe(newest.key);
    expect(requests).toBe(9);
  });

  it.each([400, 200])(
    "ends a cold archive seek after an unavailable or distant target (%s)",
    async (status) => {
      let requests = 0;
      server.use(
        http.get("*/v1/chats/:chatId/history", ({ request }) => {
          requests++;
          const before = Number(
            new URL(request.url).searchParams.get("before"),
          );
          return HttpResponse.json(
            {
              start: before - 1,
              revision: "chat-rev",
              messages: [message(`turn-${before}`)],
            },
            { status },
          );
        }),
      );
      const { result } = setup(100000, 32, undefined, 12);
      expect(result.current.loadingRestore).toBe(true);
      await waitFor(() => expect(result.current.loadingRestore).toBe(false));
      expect(requests).toBe(status === 400 ? 1 : 8);
    },
  );

  it("switches an older page between conversation and trace without fetching it twice or losing tool output", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        requests++;
        const revision = new URL(request.url).searchParams.get("revision");
        return HttpResponse.json({
          start: 0,
          revision,
          messages: [
            {
              role: "assistant",
              message_id: "old",
              content: "",
              tool_calls: [
                {
                  id: "read",
                  index: 0,
                  function: { name: "cat", arguments: "{}" },
                },
              ],
            },
            {
              role: "tool",
              tool_call_id: "read",
              content: revision === "fresh" ? "new result" : "archived result",
            },
            {
              role: "event",
              source: "test",
              subkind: "system_notice",
              content: "Notice",
            },
            { role: "assistant", message_id: "reply", content: "Done" },
          ],
        });
      }),
    );
    const { result, rerender, store, chatId } = setup(4);
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(2));
    const origin = result.current.firstItemIndex;
    expect(result.current.archivedRows[0].item?.type).toBe("tool_run");
    rerender({ trace: true });
    expect(result.current.firstItemIndex).toBe(origin - 2);
    expect(
      result.current.archivedRows.map(
        ({ item }) => item?.type === "trace" && item.message.role,
      ),
    ).toEqual(["assistant", "tool", "event", "assistant"]);
    expect(result.current.archivedRows[0].results?.get("read")?.content).toBe(
      "archived result",
    );
    rerender({ trace: false });
    expect(result.current.firstItemIndex).toBe(origin);
    expect(requests).toBe(1);

    changeRevision(store, chatId);
    expect(result.current.partial).toBe(true);
    expect(result.current.archivedRows[0].item).toBeUndefined();
    expect(result.current.archivedRows[0].results).toBeUndefined();
    rerender({ trace: true });
    expect(result.current.firstItemIndex).toBe(origin - 2);
    expect(result.current.archivedRows[0].item).toBeUndefined();
    expect(result.current.archivedRows[0].results).toBeUndefined();
    await waitFor(() => expect(result.current.partial).toBe(false));
    expect(result.current.archivedRows[0].results?.get("read")?.content).toBe(
      "new result",
    );
    expect(requests).toBe(2);
  });
  it("silently retries a temporary failure without losing the older page", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/chats/:chatId/history", () => {
        requests++;
        return requests === 1
          ? new HttpResponse(null, { status: 503 })
          : HttpResponse.json({
              start: 0,
              revision: "chat-rev",
              messages: [message("old")],
            });
      }),
    );
    const { result } = setup(1);
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(1), {
      timeout: 2_000,
    });
    expect(requests).toBe(2);
  });

  it("loads all small chat pages automatically without mutating the live tail", async () => {
    const requests: string[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        expect(query.get("revision")).toBe("chat-rev");
        const before = Number(query.get("before"));
        requests.push(String(before));
        return HttpResponse.json({
          start: before - 1,
          revision: "chat-rev",
          messages: [message(`old-${before}`)],
        });
      }),
    );
    const { result, store, chatId } = setup(2);
    expect(result.current.hasUnloadedOlder).toBe(true);
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "3",
          type: "message_added",
          index: 3,
          message: message("live"),
        }),
      );
    });
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(2));
    expect(result.current.hasUnloadedOlder).toBe(false);
    expect(requests).toEqual(["2", "1"]);
    expect(result.current.archivedRows.map((row) => row.item?.key)).toEqual([
      "old-1",
      "old-2",
    ]);
    expect(
      selectMessagesById(store.getState(), chatId).map(
        (entry) => entry.message_id,
      ),
    ).toEqual(["recent", "live"]);
  });

  it("prefetches near the top, keeps absolute row positions, and reloads only evicted pages", async () => {
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const before = Number(new URL(request.url).searchParams.get("before"));
        requests.push(before);
        const start = before - 60;
        return HttpResponse.json({
          start,
          revision: "chat-rev",
          messages: Array.from({ length: 60 }, (_, index) =>
            message(`old-${start + index}`),
          ),
        });
      }),
    );
    const { result } = setup(300, 32);
    const origin = result.current.firstItemIndex;
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 20,
        endIndex: origin + 30,
      }),
    );
    expect(requests).toEqual([]);
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 4,
        endIndex: origin + 20,
      }),
    );
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(60));
    const first = result.current.archivedRows[0];
    expect(result.current.firstItemIndex + 60).toBe(origin);
    expect(requests).toEqual([300]);
    act(() => {
      result.current.onItemMeasured(first.key, 123);
      result.current.onRangeChanged({
        startIndex: origin + 90,
        endIndex: origin + 100,
      });
    });
    expect(result.current.archivedRows[0].item).toBeDefined();
    for (let i = 0; i < 3; i++) {
      act(() =>
        result.current.onRangeChanged({
          startIndex: origin + 600,
          endIndex: origin + 620,
        }),
      );
      expect(result.current.archivedRows[0].item).toBeUndefined();
      act(() =>
        result.current.onRangeChanged({
          startIndex: origin - 35,
          endIndex: origin - 20,
        }),
      );
      expect(result.current.archivedRows[0].item?.key).toBe(first.item?.key);
      expect(result.current.archivedRows[0].height).toBe(123);
      expect(requests).toEqual([300]);
    }
    act(() => {
      result.current.onRangeChanged({
        startIndex: origin + 2000,
        endIndex: origin + 2020,
      });
    });
    await waitFor(() =>
      expect(result.current.archivedRows[0].item).toBeUndefined(),
    );
    expect(result.current.archivedRows[0]).toMatchObject({
      key: first.key,
      height: 123,
    });
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin - 35,
        endIndex: origin - 20,
      }),
    );
    await waitFor(() =>
      expect(result.current.archivedRows[0].item).toBeDefined(),
    );
    expect(result.current.archivedRows[0].key).toBe(first.key);
    expect(result.current.firstItemIndex).toBe(origin - 60);
    expect(requests).toEqual([300, 300]);
  });

  it("keeps the way back to the latest messages warm but drops it on a revision", async () => {
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        const before = Number(query.get("before"));
        requests.push(before);
        return HttpResponse.json({
          start: before - 60,
          revision: query.get("revision"),
          messages: Array.from({ length: 60 }, (_, i) =>
            message(`old-${before - i}`),
          ),
        });
      }),
    );
    const { result, store, chatId } = setup(600, 32);
    for (const count of [60, 120, 180]) {
      act(() => result.current.onStartReached());
      await waitFor(() =>
        expect(result.current.archivedRows).toHaveLength(count),
      );
    }
    const origin = result.current.firstItemIndex;
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 16,
        endIndex: origin + 20,
      }),
    );
    expect(result.current.archivedRows.at(-1)?.item?.key).toBe("old-541");
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 137,
        endIndex: origin + 155,
      }),
    );
    expect(result.current.archivedRows[0].item).toBeDefined();
    expect(requests).toEqual([600, 540, 480]);
    expect(result.current.archivedRows.at(-1)?.item?.key).toBe("old-541");
    changeRevision(store, chatId);
    expect(result.current.archivedRows.at(-1)?.item).toBeUndefined();
    await waitFor(() => expect(requests).toEqual([600, 540, 480, 600]));
  });

  it("only offers to retry a failed archive reload while its page is in range", async () => {
    const requests: string[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const params = new URL(request.url).searchParams;
        const before = Number(params.get("before"));
        const revision = params.get("revision");
        requests.push(`${revision}:${before}`);
        if (requests.length === 2)
          return new HttpResponse(null, { status: 401 });
        return HttpResponse.json({
          start: before - 60,
          revision,
          messages: Array.from({ length: 60 }, (_, i) =>
            message(`${revision}-${i}`),
          ),
        });
      }),
    );
    const { result, store, chatId } = setup(300, 80);
    const origin = result.current.firstItemIndex;
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(60));
    const move = (offset: number) =>
      act(() =>
        result.current.onRangeChanged({
          startIndex: origin + offset,
          endIndex: origin + offset + 5,
        }),
      );
    move(-35);
    changeRevision(store, chatId);
    await waitFor(() => expect(result.current.retryHistory).toBeDefined());
    move(60);
    expect(result.current.retryHistory).toBeUndefined();
    move(-35);
    expect(result.current.retryHistory).toBeDefined();
    act(() => result.current.retryHistory?.());
    await waitFor(() =>
      expect(result.current.archivedRows[0].item?.key).toBe("fresh-0"),
    );
    expect(requests).toEqual(["chat-rev:300", "fresh:300", "fresh:300"]);
    expect(result.current.retryHistory).toBeUndefined();
  });

  it("keeps measured placeholders and reloads the visible revision before adjacent pages", async () => {
    const requests: string[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        const before = Number(query.get("before"));
        const revision = query.get("revision");
        requests.push(`${revision}:${before}`);
        return HttpResponse.json({
          start: before - 60,
          revision,
          messages: Array.from({ length: 60 }, (_, i) =>
            message(
              i === 4 ? `stable-${before}` : `${revision}-${before - 60 + i}`,
            ),
          ),
        });
      }),
    );
    const { result, store, chatId } = setup(100_000, 32);
    const origin = result.current.firstItemIndex;
    for (const count of [60, 120, 180]) {
      act(() => result.current.onStartReached());
      await waitFor(() =>
        expect(result.current.archivedRows).toHaveLength(count),
      );
    }
    const visible = result.current.archivedRows[64];
    act(() => {
      result.current.onRangeChanged({
        startIndex: origin - 116,
        endIndex: origin - 110,
      });
      result.current.onItemMeasured(visible.key, 143);
    });
    changeRevision(store, chatId);

    expect(result.current.firstItemIndex).toBe(origin - 180);
    expect(result.current.archivedRows[64]).toMatchObject({
      key: visible.key,
      height: 143,
    });
    expect(result.current.archivedRows).toHaveLength(180);
    expect(
      result.current.archivedRows.every((r) => !r.item && !r.results),
    ).toBe(true);
    await waitFor(() =>
      expect(result.current.archivedRows[0].item).toBeDefined(),
    );
    expect(result.current.archivedRows[64].item?.key).toBe("stable-99940");
    expect(result.current.archivedRows[64].height).toBe(143);
    expect(result.current.archivedRows[65].item?.key).toBe("fresh-99885");
    expect(result.current.archivedRows[120].item).toBeUndefined();
    expect(requests.slice(3)).toEqual(["fresh:99940", "fresh:99880"]);
  });

  it("leaves the rows of a returning reader unfolded, also when their page reloads", async () => {
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        return HttpResponse.json({
          start: Number(query.get("before")) - 4,
          revision: query.get("revision"),
          messages: ["a", "b", "c", "d"].map((id) => ({
            role: "assistant",
            message_id: id,
            content: `Step ${id}`,
            tool_calls: [
              { id, index: 0, function: { name: "cat", arguments: "{}" } },
            ],
          })),
        });
      }),
    );
    const { result, rerender, store, chatId } = setup(
      300,
      32,
      undefined,
      297,
      new Set(["b"]),
    );
    const keys = () => result.current.archivedRows.map((row) => row.item?.key);
    const unfolded = ["run:a", "b", "run:c"];
    await waitFor(() => expect(keys()).toEqual(unfolded));

    rerender({ trace: false, held: new Set() });
    changeRevision(store, chatId);
    expect(keys()).toEqual([undefined, undefined, undefined]);
    await waitFor(() => expect(keys()).toEqual(unfolded));
  });

  it("repairs shorter and overlapping revision pages without gaps or duplicate messages", async () => {
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        const before = Number(query.get("before"));
        const revision = query.get("revision");
        requests.push(before);
        const start =
          revision === "chat-rev" ? before - 60 : before === 300 ? 260 : 180;
        return HttpResponse.json({
          start,
          revision,
          messages: Array.from({ length: before - start }, (_, i) =>
            message(`${revision}-${start + i}`),
          ),
        });
      }),
    );
    const { result, store, chatId } = setup(300, 32);
    const origin = result.current.firstItemIndex;
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(60));
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(120));
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin - 65,
        endIndex: origin - 35,
      }),
    );
    changeRevision(store, chatId);
    await waitFor(() =>
      expect(result.current.archivedRows.map((row) => row.item?.key)).toEqual(
        Array.from({ length: 120 }, (_, i) => `fresh-${180 + i}`),
      ),
    );
    expect(result.current.firstItemIndex).toBe(origin - 120);
    expect(requests).toEqual([300, 240, 240, 300, 260]);
  });

  it("does not chase a vanished range backwards when fresh messages are hidden", async () => {
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const query = new URL(request.url).searchParams;
        const before = Number(query.get("before"));
        const revision = query.get("revision");
        requests.push(before);
        return HttpResponse.json({
          start: before - 60,
          revision,
          messages: Array.from({ length: 60 }, (_, i) =>
            revision === "fresh" && i > 0
              ? { role: "tool", tool_call_id: `hidden-${i}`, content: "hidden" }
              : message(`${revision}-${before - 60 + i}`),
          ),
        });
      }),
    );
    const { result, store, chatId } = setup(300, 32);
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(60));
    const first = result.current.firstItemIndex;
    act(() =>
      result.current.onRangeChanged({
        startIndex: first + 16,
        endIndex: first + 19,
      }),
    );
    changeRevision(store, chatId);
    await waitFor(() =>
      expect(result.current.archivedRows[0]?.item?.key).toBe("fresh-240"),
    );
    expect(result.current.archivedRows).toHaveLength(1);
    expect(requests).toEqual([300, 300]);
  });

  it("forgets the window and range when the workspace changes, even on return", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/chats/:chatId/history", () => {
        requests++;
        return HttpResponse.json({
          start: 240,
          revision: "chat-rev",
          messages: Array.from({ length: 60 }, (_, i) => message(`old-${i}`)),
        });
      }),
    );
    const { result, store } = setup(300, 32);
    act(() => {
      store.dispatch(updateConfig({ currentWorkspaceName: "original" }));
    });
    const origin = result.current.firstItemIndex;
    act(() => result.current.onStartReached());
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(60));
    for (const currentWorkspaceName of ["other", "original"]) {
      act(() => {
        store.dispatch(updateConfig({ currentWorkspaceName }));
      });
      expect(result.current.firstItemIndex).toBe(origin);
      expect(result.current.archivedRows).toHaveLength(0);
    }
    expect(requests).toBe(1);
  });

  it("automatically fetches and retains the newest 32 rows across transport pages", async () => {
    const requests: number[] = [];
    server.use(
      http.get("*/v1/chats/:chatId/history", ({ request }) => {
        const before = Number(new URL(request.url).searchParams.get("before"));
        requests.push(before);
        const start = before - 10;
        return HttpResponse.json({
          start,
          revision: "chat-rev",
          messages: Array.from({ length: 10 }, (_, index) =>
            message(`old-${start + index}`),
          ),
        });
      }),
    );
    const { result } = setup(300, 5);
    const origin = result.current.firstItemIndex;
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 250,
        endIndex: origin + 270,
      }),
    );
    await waitFor(() => expect(result.current.archivedRows).toHaveLength(30));
    expect(requests).toEqual([300, 290, 280]);
    expect(
      result.current.archivedRows.every((row) => row.item !== undefined),
    ).toBe(true);
    act(() =>
      result.current.onRangeChanged({
        startIndex: origin + 450,
        endIndex: origin + 470,
      }),
    );
    expect(
      result.current.archivedRows.every((row) => row.item !== undefined),
    ).toBe(true);
  });

  it("takes a reader far up a moved window back to their page alone", async () => {
    const requests = servePages(20);
    const { result, rerender, store, chatId } = setup(
      300,
      32,
      undefined,
      undefined,
      undefined,
      "session",
    );
    await loadPages(result, 20, 10);
    const place = result.current.archivedRows[5];
    act(() => result.current.onItemMeasured(place.key, 143));
    requests.length = 0;

    moveWindow(store, chatId, 333);
    expect(result.current.archivedRows).toEqual([]);
    rerender({ trace: false, restore: 105 });
    expect(result.current.loadingRestore).toBe(true);
    await waitFor(() => expect(result.current.loadingRestore).toBe(false));

    // What the window left behind, then the page being read.
    expect(requests).toEqual([333, 313, 120]);
    const rows = result.current.archivedRows;
    expect(rows).toHaveLength(233);
    expect(rows[5]).toMatchObject({
      key: place.key,
      height: 143,
      item: { key: "m105" },
    });
    expect(rows.slice(20, 200).every((row) => !row.item && !row.results)).toBe(
      true,
    );
    expect(rows.slice(200).map((row) => row.item?.key)).toEqual(
      Array.from({ length: 33 }, (_, i) => `m${300 + i}`),
    );
  });

  it.each<ChatMessages[number]>([
    { role: "tool", tool_call_id: "call", content: "result" },
    { role: "diff", tool_call_id: "call", content: [] },
  ])(
    "does not part a tool call from its $role where the old window began",
    async (answer) => {
      servePages(20);
      const { result, rerender, store, chatId } = setup(
        300,
        32,
        undefined,
        undefined,
        undefined,
        "session",
      );
      await loadPages(result, 20, 2);
      // An earlier message is gone, so the numbers have shifted.
      const requests = servePages(20, (index) =>
        index === 300 ? answer : message(`m${index}`),
      );
      moveWindow(store, chatId, 313);
      rerender({ trace: false, restore: 285 });
      await waitFor(() => expect(result.current.loadingRestore).toBe(false));
      expect(requests).toEqual([313, 293]);
      expect(result.current.archivedRows.every((row) => row.item)).toBe(true);
    },
  );

  it.each([
    [true, 12],
    [false, 8],
  ])(
    "walks back to a row the window left behind (in place: %s)",
    async (returning, pages) => {
      const requests = servePages(10);
      const { result, rerender, store, chatId } = setup(300, 32);
      moveWindow(store, chatId, 420);
      rerender({ trace: false, restore: 305, returning });
      await waitFor(() => expect(result.current.loadingRestore).toBe(false));
      expect(requests).toHaveLength(pages);
      const keys = result.current.archivedRows.map((row) => row.item?.key);
      expect(keys.includes("m305")).toBe(returning);
    },
  );

  it("reloads a page that was cut where the old window began", async () => {
    const requests = servePages(600);
    const { result, rerender, store, chatId } = setup(
      6000,
      32,
      undefined,
      undefined,
      undefined,
      "session",
    );
    await loadPages(result, 600, 4);
    requests.length = 0;
    moveWindow(store, chatId, 6100);
    rerender({ trace: false, restore: 3700 });
    await waitFor(() => expect(result.current.loadingRestore).toBe(false));
    expect(requests).toEqual([6100, 4200]);
    const first = result.current.firstItemIndex;
    const move = (startIndex: number) =>
      act(() =>
        result.current.onRangeChanged({ startIndex, endIndex: startIndex + 5 }),
      );
    move(first + 100);
    expect(result.current.archivedRows.at(-1)?.item).toBeUndefined();
    move(first + 2450);
    await waitFor(() =>
      expect(result.current.archivedRows.at(-1)?.item?.key).toBe("m6099"),
    );
    expect(requests).toEqual([6100, 4200, 6100]);
    expect(result.current.retryHistory).toBeUndefined();
    expect(result.current.archivedRows).toHaveLength(2500);
  });

  it.each([
    ["conflicting", 409],
    ["closed", 404],
  ])(
    "asks for the chat again instead of retrying a %s revision",
    async (_, status) => {
      let requests = 0;
      server.use(
        http.get("*/v1/chats/:chatId/history", () => {
          requests++;
          return new HttpResponse(null, { status });
        }),
      );
      const { result, store, chatId } = setup(300, 32);
      act(() => result.current.onStartReached());
      await waitFor(() => expect(requests).toBe(1));
      await waitFor(() =>
        expect(store.getState().chat.sse_refresh_requested).toBe(chatId),
      );
      const first = result.current.firstItemIndex;
      act(() =>
        result.current.onRangeChanged({
          startIndex: first + 3,
          endIndex: first + 4,
        }),
      );
      act(() => result.current.onStartReached());
      expect(requests).toBe(1);
      expect(result.current.retryHistory).toBeUndefined();
      expect(result.current.archivedRows).toEqual([]);
    },
  );
});
