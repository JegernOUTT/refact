import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { act as testingAct, renderHook } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { Provider } from "react-redux";
import type { PropsWithChildren } from "react";
import { setUpStore } from "../../app/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { selectMessagesById } from "../../features/Chat/Thread/selectors";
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
    ...renderHook(() => useChatHistoryWindow(chatId, recent, estimateHeight), {
      wrapper,
    }),
  };
}

describe("automatic chat history pagination", () => {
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
