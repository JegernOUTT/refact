import { fireEvent } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { beforeEach, expect, it, onTestFinished, vi } from "vitest";
import { chatSnapshot } from "../../__tests__/chatBusFixture";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import type { ChatMessages } from "../../services/refact/types";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

type VirtuosoCall = {
  firstItemIndex: number;
  initialTopMostItemIndex?: { index: number | "LAST"; align: string };
  rangeChanged: (range: { startIndex: number; endIndex: number }) => void;
};

const calls = globalThis as unknown as { __VIRTUOSO_CALLS__: VirtuosoCall[] };

const rowKeys = () =>
  screen
    .getAllByTestId("chat-virtuoso-item")
    .map((row) => row.dataset.chatScrollAnchorKey);

// The row the list was mounted at. More history can have loaded above it since.
function startRow() {
  const [mounted, ...updates] = calls.__VIRTUOSO_CALLS__;
  const { index, align } = mounted.initialTopMostItemIndex ?? {};
  const { firstItemIndex } = updates.at(-1) ?? mounted;
  const added = mounted.firstItemIndex - firstItemIndex;
  return { key: rowKeys()[Number(index) + added], align };
}

function renderRowsUpTo(key: string) {
  const list = calls.__VIRTUOSO_CALLS__.at(-1);
  if (!list) throw new Error("expected the virtual list");
  const startIndex = list.firstItemIndex;
  act(() =>
    list.rangeChanged({
      startIndex,
      endIndex: startIndex + rowKeys().indexOf(key),
    }),
  );
}

function renderLongChat() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  runtime.thread.messages = [
    { role: "user", message_id: "request", content: "Keep going" },
  ];
  runtime.history = { start: 1000, revision: "revision" };
  const ui = <ChatContent onStopStreaming={() => undefined} />;
  const { store, unmount } = render(ui, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  let seq = 0;
  const startReply = (id: string) => {
    const event = { chat_id: chatId, message_id: id };
    act(() => {
      store.dispatch(
        applyChatEvent({
          ...event,
          seq: String(++seq),
          type: "stream_started",
        }),
      );
      store.dispatch(
        applyChatEvent({
          ...event,
          seq: String(++seq),
          type: "stream_delta",
          ops: [{ op: "append_content", text: `Reply ${id}` }],
        }),
      );
    });
  };
  const leaveAndReturn = () => {
    unmount();
    render(ui, { store });
  };
  return { startReply, leaveAndReturn };
}

const lastTurn: ChatMessages = [
  { role: "user", message_id: "ask", content: "Look around" },
  {
    role: "assistant",
    message_id: "step",
    content: "Reading here",
    tool_calls: [
      { id: "call", index: 0, function: { name: "cat", arguments: "{}" } },
    ],
  },
  { role: "tool", tool_call_id: "call", content: "result" },
];

function renderClosedChat(messages = lastTurn) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].thread.messages = messages;
  chat.threads[chatId].history = { start: 1000, revision: "closed" };
  const { store } = render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  return {
    reopen: (start = 1003) =>
      act(() => {
        store.dispatch(
          applyChatEvent({
            ...chatSnapshot(chatId, "9"),
            messages: [
              ...lastTurn.slice(start - 1000),
              { role: "user", message_id: "next", content: "Go on" },
            ],
            history: { start, revision: "reopened" },
          }),
        );
      }),
    removeOlder: (index: number, reply?: string) =>
      act(() => {
        store.dispatch(
          applyChatEvent({
            chat_id: chatId,
            seq: "9",
            type: "message_removed",
            message_id: `m${index}`,
            index,
            history_revision: "removed",
          }),
        );
        if (reply)
          store.dispatch(
            applyChatEvent({
              chat_id: chatId,
              seq: "10",
              type: "message_added",
              message: {
                role: "assistant",
                message_id: "reply",
                content: reply,
              },
              index: 1002,
            }),
          );
      }),
  };
}

// Puts the row 40px above the top edge of the view, as a reader who scrolled up.
function readAt(key: string) {
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  scroller.dataset.virtuosoScroller = "true";
  Object.defineProperties(scroller, {
    clientHeight: { configurable: true, value: 600 },
    scrollHeight: { configurable: true, value: 5000 },
  });
  const at = rowKeys().indexOf(key);
  screen.getAllByTestId("chat-virtuoso-item").forEach((row, index) => {
    row.getBoundingClientRect = () =>
      new DOMRect(0, (index - at) * 100 - 40, 800, 100);
  });
  fireEvent.wheel(scroller, { deltaY: -20 });
}

// Serves message N as "Message N", in pages of 20.
function serveNumberedPages(
  at: (index: number) => ChatMessages[number] | undefined = () => undefined,
) {
  const requests: number[] = [];
  server.use(
    http.get("*/v1/chats/:chatId/history", ({ request }) => {
      const query = new URL(request.url).searchParams;
      const before = Number(query.get("before"));
      const start = before - 20;
      requests.push(before);
      return HttpResponse.json({
        start,
        revision: query.get("revision"),
        messages: Array.from({ length: 20 }, (_, i) => {
          const index = start + i;
          return (
            at(index) ?? {
              role: "user",
              message_id: `m${index}`,
              content: `Message ${index}`,
            }
          );
        }),
      });
    }),
  );
  return requests;
}

beforeEach(() => {
  calls.__VIRTUOSO_CALLS__ = [];
  server.use(
    http.get(
      "*/v1/chats/:chatId/history",
      () => new HttpResponse(null, { status: 401 }),
    ),
  );
});

it("mounts rows without an entrance that moves their text", () => {
  renderLongChat().startReply("a");
  const rows = screen.getAllByTestId("chat-virtuoso-item");
  expect(rows).toHaveLength(2);
  for (const row of rows)
    expect(
      row.querySelector(".rf-enter-rise, .rf-enter-scale, .rf-grow-in"),
    ).toBeNull();
});

it("leaves a finished reply as it is drawn while the chat gets ready to write the next one", () => {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const drawing = '```svg\n<svg viewBox="0 0 8 8"></svg>\n```';
  chat.threads[chatId].thread.messages = [
    { role: "user", message_id: "ask", content: "Draw it" },
    {
      role: "assistant",
      message_id: "drawn",
      content: `Reading here\n\n${drawing}`,
      finish_reason: "tool_calls",
      tool_calls: [
        { id: "call", index: 0, function: { name: "cat", arguments: "{}" } },
      ],
    },
    { role: "tool", tool_call_id: "call", content: "result" },
  ];
  const { store } = render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: {
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    },
  });
  const drawn = screen.getByTestId("svg-render");
  const dispatch = (event: Record<string, unknown>) =>
    act(() => {
      store.dispatch(
        applyChatEvent({ chat_id: chatId, ...event } as Parameters<
          typeof applyChatEvent
        >[0]),
      );
    });

  dispatch({ seq: "1", type: "runtime_updated", state: "generating" });
  expect(screen.getByTestId("svg-render")).toBe(drawn);

  dispatch({ seq: "2", type: "stream_started", message_id: "next" });
  dispatch({
    seq: "3",
    type: "stream_delta",
    message_id: "next",
    ops: [{ op: "append_content", text: drawing }],
  });
  expect(screen.getByTestId("svg-render")).toBe(drawn);
});

it("keeps a reply that began after detaching once the reader has reached it", () => {
  const { startReply } = renderLongChat();
  startReply("a");
  fireEvent.wheel(screen.getByTestId("chat-virtuoso-scroller"), {
    deltaY: -20,
  });
  startReply("b");
  expect(rowKeys()).toEqual(["request", "a", "b"]);

  renderRowsUpTo("b");
  startReply("c");
  expect(rowKeys()).toEqual(["request", "a", "b", "c"]);

  startReply("d");
  expect(rowKeys()).toEqual(["request", "a", "b", "run:c", "d"]);
});

it("keeps a reply unfolded for a reader who scrolls up just before the next one begins", () => {
  const { startReply } = renderLongChat();
  startReply("a");
  act(() => {
    screen
      .getByTestId("chat-virtuoso-scroller")
      .dispatchEvent(new WheelEvent("wheel", { bubbles: true, deltaY: -20 }));
    startReply("b");
  });
  expect(rowKeys()).toEqual(["request", "a", "b"]);

  fireEvent.click(screen.getByTitle("Follow stream"));
  expect(rowKeys()).toEqual(["request", "run:a", "b"]);
});

it("finds the replies a reader had open still unfolded on return to the chat", () => {
  const { startReply, leaveAndReturn } = renderLongChat();
  startReply("a");
  readAt("a");
  startReply("b");
  renderRowsUpTo("b");
  startReply("c");
  const open = ["request", "a", "b", "c"];
  expect(rowKeys()).toEqual(open);
  readAt("b");
  leaveAndReturn();
  expect(rowKeys()).toEqual(open);
});

it("returns a detached reader to their row when a reopened chat loads a later window", async () => {
  let release: () => void = () => undefined;
  const page = new Promise<void>((resolve) => {
    release = resolve;
  });
  const requests: string[] = [];
  server.use(
    http.get("*/v1/chats/:chatId/history", async ({ request }) => {
      requests.push(new URL(request.url).search);
      await page;
      return HttpResponse.json({
        start: 1000,
        revision: "reopened",
        messages: lastTurn,
      });
    }),
  );
  const { reopen } = renderClosedChat();
  readAt("step");
  reopen();
  // Still scrolling while the page loads must not cost the reader their place.
  fireEvent.wheel(await screen.findByTestId("chat-loading"), { deltaY: -20 });
  calls.__VIRTUOSO_CALLS__ = [];
  release();

  expect(await screen.findByText("Reading here")).toBeInTheDocument();
  expect(requests.slice(0, 2)).toEqual([
    "?before=1000&revision=closed",
    "?before=1003&revision=reopened",
  ]);
  expect(startRow()).toEqual({ key: "history:1003:1:step", align: "start" });
  // A new request would otherwise fold the message being read into a group.
  expect(rowKeys()).toEqual([
    "history:1003:0:ask",
    "history:1003:1:step",
    "next",
  ]);
});

it("lets a reader leave when the page they were on does not come back", async () => {
  server.use(
    http.get("*/v1/chats/:chatId/history", () => new Promise(() => undefined)),
  );
  const { reopen } = renderClosedChat();
  readAt("step");
  const now = vi.spyOn(performance, "now");
  onTestFinished(() => now.mockRestore());
  reopen();
  const scroll = async () =>
    fireEvent.wheel(await screen.findByTestId("chat-loading"), { deltaY: 20 });
  await scroll();
  expect(screen.getByTestId("chat-loading")).toBeInTheDocument();
  now.mockReturnValue(performance.now() + 5000);
  await scroll();
  expect(screen.queryByTestId("chat-loading")).toBeNull();
  expect(rowKeys()).toEqual(["next"]);
});

it("leaves the row being read unfolded when it is still in the later window", async () => {
  serveNumberedPages((index) => lastTurn[index - 1000]);
  const { reopen } = renderClosedChat();
  readAt("step");
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  reopen(1001);

  await waitFor(() => expect(rowKeys()).toContain("history:1001:19:ask"));
  expect(rowKeys().slice(-2)).toEqual(["step", "next"]);
  // Virtuoso keeps sizes by position: with rows gone above, only a new list
  // can put the reader back.
  expect(screen.getByTestId("chat-virtuoso-scroller")).not.toBe(scroller);
});

it("fetches only the page being read when the window moves under older history", async () => {
  const requests = serveNumberedPages();
  const { reopen } = renderClosedChat();
  readAt("step");
  for (const first of [980, 960, 940]) {
    renderRowsUpTo(rowKeys()[0] ?? "");
    await screen.findByText(`Message ${first}`);
  }
  readAt("history:960:5:m945");
  requests.length = 0;
  reopen(1013);
  calls.__VIRTUOSO_CALLS__ = [];

  expect(await screen.findByText("Message 945")).toBeInTheDocument();
  expect(requests.slice(0, 2)).toEqual([1013, 960]);
  expect(startRow()).toEqual({ key: "history:960:5:m945", align: "start" });
});

it.each([undefined, "Meanwhile"])(
  "keeps the list up for a reader of recent rows when an older message is removed (new reply: %s)",
  (reply) => {
    const { removeOlder } = renderClosedChat();
    readAt("step");
    const scroller = screen.getByTestId("chat-virtuoso-scroller");
    removeOlder(900, reply);
    expect(screen.queryByTestId("chat-loading")).toBeNull();
    expect(screen.getByTestId("chat-virtuoso-scroller")).toBe(scroller);
    expect(rowKeys()).toEqual(["ask", "step", ...(reply ? ["reply"] : [])]);
  },
);

it("returns a reader inside a run that reaches into the archive when an older message is removed", async () => {
  const step = (index: number): ChatMessages[number] =>
    index % 2
      ? { role: "tool", tool_call_id: `c${index - 1}`, content: "result" }
      : {
          role: "assistant",
          message_id: `m${index}`,
          content: "",
          tool_calls: [
            {
              id: `c${index}`,
              index: 0,
              function: { name: "cat", arguments: "{}" },
            },
          ],
        };
  serveNumberedPages((index) => (index < 990 ? undefined : step(index)));
  const { removeOlder } = renderClosedChat([
    step(1000),
    step(1001),
    { role: "assistant", message_id: "report", content: "Done" },
  ]);
  renderRowsUpTo(rowKeys()[0] ?? "");
  await screen.findByText("Message 980");
  fireEvent.click(screen.getByTestId("tool-run-toggle"));
  readAt("run:m1000");
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  const steps = () =>
    Array.from(scroller.querySelectorAll<HTMLElement>("[data-member-key]"));
  expect(steps().map(({ dataset }) => dataset.memberKey)).toEqual(
    [990, 992, 994, 996, 998, 1000].map((index) => `m${index}`),
  );
  steps().forEach((member, index) => {
    member.getBoundingClientRect = () =>
      new DOMRect(0, (index - 2) * 100 - 40, 800, 100);
  });
  serveNumberedPages((index) => (index < 989 ? undefined : step(index + 1)));
  calls.__VIRTUOSO_CALLS__ = [];
  removeOlder(900);

  await waitFor(() =>
    expect(document.querySelector('[data-member-key="m994"]')).not.toBeNull(),
  );
  expect(screen.getByTestId("chat-virtuoso-scroller")).not.toBe(scroller);
  expect(startRow()).toEqual({ key: "run:m1000", align: "start" });
});

it("takes a reader whose older message is removed to the one after it", async () => {
  serveNumberedPages();
  const { removeOlder } = renderClosedChat();
  readAt("step");
  for (const first of [980, 960, 940]) {
    renderRowsUpTo(rowKeys()[0] ?? "");
    await screen.findByText(`Message ${first}`);
  }
  readAt("history:960:5:m945");
  const requests = serveNumberedPages((index) => ({
    role: "user",
    message_id: `m${index < 945 ? index : index + 1}`,
    content: `Now ${index}`,
  }));
  removeOlder(945);
  calls.__VIRTUOSO_CALLS__ = [];

  expect(await screen.findByText("Now 945")).toBeInTheDocument();
  expect(requests.slice(0, 2)).toEqual([999, 960]);
  expect(startRow()).toEqual({ key: "history:960:5:m946", align: "start" });
});

it("finds the row being read however much the chat has grown", async () => {
  const requests = serveNumberedPages((index) =>
    index < 1003 ? lastTurn[index - 1000] : undefined,
  );
  const { reopen } = renderClosedChat();
  readAt("step");
  reopen(1220);

  expect(await screen.findByText("Reading here")).toBeInTheDocument();
  expect(requests.filter((before) => before > 1000)).toEqual(
    Array.from({ length: 11 }, (_, page) => 1220 - 20 * page),
  );
});

it("keeps the list mounted at the live end when a reopened chat loads a later window", () => {
  const { reopen } = renderClosedChat();
  const scroller = screen.getByTestId("chat-virtuoso-scroller");
  reopen();
  expect(rowKeys()).toEqual(["next"]);
  expect(screen.getByTestId("chat-virtuoso-scroller")).toBe(scroller);
});
