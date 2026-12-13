import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { act as testingAct, renderHook } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { Provider } from "react-redux";
import type { PropsWithChildren } from "react";
import { setUpStore } from "../../app/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { selectMessagesById } from "../../features/Chat/Thread/selectors";
import { updateConfig } from "../../features/Config/configSlice";
import { server } from "../../utils/mockServer";
import { createDefaultChatState, waitFor } from "../../utils/test-utils";
import { useChatHistoryWindow } from "./LoadChatHistory";

const act = testingAct as typeof domAct;

const message = (id: string) => ({
  role: "user" as const,
  message_id: id,
  content: id,
});
const estimateHeight = () => 75;

function setup(start: number, recentCount = 1) {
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
  return {
    chatId,
    store,
    recent,
    ...renderHook(
      ({ trace }) =>
        useChatHistoryWindow(chatId, recent, estimateHeight, trace),
      {
        initialProps: { trace: false },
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

describe("automatic chat history pagination", () => {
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

  it("does not endlessly retry a conflicting revision or install an invalid page", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/chats/:chatId/history", () => {
        requests++;
        return new HttpResponse(null, { status: 409 });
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
    expect(result.current.archivedRows).toEqual([]);
  });
});
