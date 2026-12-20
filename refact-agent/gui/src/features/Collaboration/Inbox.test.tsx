import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, renderHook, screen, within } from "../../utils/test-utils";
import type { ChatHistoryItem, HistoryState } from "../History/historySlice";
import { Inbox, useInboxJumpConsumer } from "./Inbox";
import type { CollaborationSend } from "./shared";
import type {
  Actor,
  Agent,
  InboxItem,
  Reply,
  Run,
  Snapshot,
  Thread,
} from "./types";

// The shared setup file already loads the app graph (including the real
// collaboration client and navigation hook); start this file from a fresh
// registry so the mocks below replace them for the inbox under test.
vi.hoisted(() => vi.resetModules());

const mocks = vi.hoisted(() => ({
  inbox: {
    items: [] as InboxItem[],
    loading: false,
    error: undefined as string | undefined,
  },
  refresh: vi.fn(),
  markRead: vi.fn<(chatId: string, itemId: string) => Promise<void>>(),
  navigate: vi.fn<(url: string, origin?: unknown) => Promise<boolean>>(),
}));

vi.mock("./client", () => ({
  useCollaborationInbox: () => ({ ...mocks.inbox, refresh: mocks.refresh }),
  useInboxMarkRead: () => mocks.markRead,
}));

vi.mock("../../hooks/useInternalNavigation", () => ({
  useInternalNavigation: () => ({
    navigate: mocks.navigate,
    navigateWithOutcome: vi.fn(),
    navigateKnownAgent: vi.fn(),
    navigateLocalTaskChat: vi.fn(),
    pending: false,
    showProgress: false,
    error: null,
  }),
}));

const me: Actor = { id: "u-me", name: "Mia", kind: "user" };
const ann: Actor = { id: "u-ann", name: "Ann", kind: "user" };
const bob: Actor = { id: "u-bob", name: "Bob", kind: "user" };
const fern: Actor = { id: "agent-fern", name: "fern-27", kind: "agent" };

const T0 = Date.UTC(2025, 0, 6, 16, 0, 0);

function reply(
  id: string,
  author: Actor,
  body: string,
  at: number,
  extra: Partial<Reply> = {},
): Reply {
  return { id, author, body, created_at_ms: at, mentions: [], ...extra };
}

function thread(
  id: string,
  messageId: string,
  replies: Reply[],
  extra: Partial<Thread> = {},
): Thread {
  return {
    id,
    message_id: messageId,
    replies,
    following: false,
    unread: 0,
    ...extra,
  };
}

function snapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    chat_id: "chat-a",
    revision: 1,
    me,
    members: [me, ann, bob],
    agents: [],
    threads: [],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...overrides,
  };
}

function item(overrides: Partial<InboxItem> & { id: string }): InboxItem {
  return {
    chat_id: "chat-a",
    message_id: "m-1",
    kind: "mention",
    title: overrides.id,
    created_at_ms: T0,
    read: false,
    ...overrides,
  };
}

const codeAnchor = {
  kind: "code",
  resource: "src/eval.py",
  revision: "abc123",
  selection: "L12",
};
const tableAnchor = {
  kind: "table_row",
  resource: "results.md#table-1",
  revision: "abc123",
  selection: "row 3",
};

/** One message carrying a plain thread and two artifact threads. */
function twoAnchorSnapshot(chatId: string, prefix: string): Snapshot {
  return snapshot({
    chat_id: chatId,
    threads: [
      thread(`${prefix}0`, "m-5", [
        reply(`${prefix}r0`, ann, "Plain note", T0),
      ]),
      thread(
        `${prefix}1`,
        "m-5",
        [reply(`${prefix}r1`, bob, "Check line 12 please", T0 + 1_000)],
        { anchor: codeAnchor },
      ),
      thread(
        `${prefix}2`,
        "m-5",
        [reply(`${prefix}r2`, ann, "Row 3 looks off", T0 + 2_000)],
        { anchor: tableAnchor },
      ),
    ],
  });
}

function historyChat(
  id: string,
  title: string,
  extra: Partial<ChatHistoryItem> = {},
): ChatHistoryItem {
  return {
    id,
    title,
    messages: [],
    model: "",
    createdAt: new Date(T0).toISOString(),
    updatedAt: new Date(T0).toISOString(),
    ...extra,
  } as unknown as ChatHistoryItem;
}

function history(chats: ChatHistoryItem[]): HistoryState {
  return {
    chats: Object.fromEntries(chats.map((chat) => [chat.id, chat])),
    isLoading: false,
    loadError: null,
    pagination: {
      cursor: null,
      hasMore: false,
      totalCount: null,
      generation: 0,
    },
  };
}

const defaultHistory = history([
  historyChat("chat-a", "Dataset change", { alias: "heavy-2" }),
  historyChat("chat-b", "Training restart", {
    alias: "fern-27",
    authors: [{ id: "u-ann", name: "Ann" }],
  }),
]);

function setup(
  view: string,
  snap: Snapshot,
  options: { messageId?: string; chats?: HistoryState } = {},
) {
  const send = vi.fn<CollaborationSend>().mockResolvedValue(undefined);
  const openThread = vi.fn();
  const props = {
    snapshot: snap,
    send,
    openThread,
    quote: vi.fn(),
    messageId: options.messageId ?? "m-1",
    close: vi.fn(),
    view,
  };
  const utils = render(<Inbox {...props} />, {
    preloadedState: { history: options.chats ?? defaultHistory },
  });
  return { ...utils, send, openThread, props };
}

beforeEach(() => {
  mocks.inbox.items = [];
  mocks.inbox.loading = false;
  mocks.inbox.error = undefined;
  mocks.refresh.mockReset();
  mocks.markRead.mockReset().mockResolvedValue(undefined);
  mocks.navigate.mockReset().mockResolvedValue(true);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("Inbox view", () => {
  it("dedupes reconnect copies, puts unread blockers first and filters", async () => {
    mocks.inbox.items = [
      item({
        id: "i-mention",
        title: "Ann mentioned you",
        created_at_ms: T0 + 3_000,
      }),
      item({
        id: "i-blocker",
        kind: "blocker",
        title: "Eval blocked on GPU",
        created_at_ms: T0 + 1_000,
      }),
      item({
        id: "i-mention",
        title: "Ann mentioned you",
        created_at_ms: T0 + 3_000,
      }),
      item({ id: "i-read", kind: "reply", title: "Old reply", read: true }),
      item({
        id: "i-approval",
        chat_id: "chat-b",
        kind: "approval",
        title: "Approve shell in training",
        created_at_ms: T0 + 2_000,
      }),
    ];
    const { user } = setup("inbox", snapshot());

    const region = screen.getByRole("region", { name: "Inbox" });
    const list = within(region).getByRole("list", { name: "Inbox items" });
    const titles = within(list)
      .getAllByRole("listitem")
      .map((row) => row.querySelector("p")?.textContent);
    expect(titles).toEqual([
      "Unread: Approve shell in training",
      "Unread: Eval blocked on GPU",
      "Unread: Ann mentioned you",
    ]);
    expect(within(list).getByText("Training restart")).toBeInTheDocument();
    expect(within(region).getByText("3 unread")).toBeInTheDocument();

    await user.click(screen.getByRole("radio", { name: "All" }));
    expect(
      screen.getByRole("button", { name: "Open: Old reply" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Mark read: Old reply" }),
    ).toBeNull();

    await user.click(screen.getByRole("radio", { name: "This chat" }));
    expect(
      screen.queryByRole("button", { name: "Open: Approve shell in training" }),
    ).toBeNull();
    expect(screen.getAllByRole("listitem")).toHaveLength(3);
  });

  it("opens a same-chat item in its thread and marks it read", async () => {
    mocks.inbox.items = [
      item({ id: "i-1", title: "Ann mentioned you", message_id: "m-7" }),
    ];
    const { user, openThread } = setup("inbox", snapshot());

    await user.click(
      screen.getByRole("button", { name: "Open: Ann mentioned you" }),
    );

    expect(openThread).toHaveBeenCalledWith("m-7");
    expect(mocks.navigate).not.toHaveBeenCalled();
    await vi.waitFor(() =>
      expect(mocks.markRead).toHaveBeenCalledWith("chat-a", "i-1"),
    );
  });

  it("jumps across authorized chats and opens the exact thread once it lands", async () => {
    mocks.inbox.items = [
      item({
        id: "i-x",
        chat_id: "chat-b",
        message_id: "m-5",
        thread_id: "t-b2",
        title: "Review eval.py",
      }),
    ];
    const { user, openThread } = setup("inbox", snapshot());

    await user.click(
      screen.getByRole("button", { name: "Open: Review eval.py" }),
    );

    expect(mocks.navigate).toHaveBeenCalledWith("refact://chat/chat-b", {
      chatId: "chat-a",
    });
    expect(openThread).not.toHaveBeenCalled();
    expect(mocks.markRead).not.toHaveBeenCalled();

    const landed = vi.fn();
    const consumer = renderHook(
      ({ snap }: { snap?: Snapshot }) =>
        useInboxJumpConsumer("chat-b", "u-me", landed, snap),
      { initialProps: { snap: undefined as Snapshot | undefined } },
    );
    expect(landed).not.toHaveBeenCalled();
    consumer.rerender({ snap: snapshot() });
    expect(landed).not.toHaveBeenCalled();
    consumer.rerender({ snap: twoAnchorSnapshot("chat-b", "t-b") });

    expect(landed).toHaveBeenCalledTimes(1);
    expect(landed).toHaveBeenCalledWith("m-5", tableAnchor);
    await vi.waitFor(() =>
      expect(mocks.markRead).toHaveBeenCalledWith("chat-b", "i-x"),
    );
    expect(consumer.result.current).toBeNull();

    const again = vi.fn();
    renderHook(() =>
      useInboxJumpConsumer(
        "chat-b",
        "u-me",
        again,
        twoAnchorSnapshot("chat-b", "t-b"),
      ),
    );
    expect(again).not.toHaveBeenCalled();
  });

  it("reports a cross-chat thread the member cannot see and leaves it unread", async () => {
    mocks.inbox.items = [
      item({
        id: "i-x",
        chat_id: "chat-b",
        message_id: "m-5",
        thread_id: "t-b9",
        title: "Hidden thread",
      }),
    ];
    const { user } = setup("inbox", snapshot());
    await user.click(
      screen.getByRole("button", { name: "Open: Hidden thread" }),
    );

    const landed = vi.fn();
    const consumer = renderHook(() =>
      useInboxJumpConsumer(
        "chat-b",
        "u-me",
        landed,
        twoAnchorSnapshot("chat-b", "t-b"),
      ),
    );

    expect(landed).not.toHaveBeenCalled();
    expect(consumer.result.current).toBe(
      "That thread is not available to you in this chat any more.",
    );
    expect(mocks.markRead).not.toHaveBeenCalled();
  });

  it("opens the exact same-chat artifact thread when one message has two", async () => {
    mocks.inbox.items = [
      item({
        id: "i-table",
        message_id: "m-5",
        thread_id: "t-a2",
        title: "Row 3 looks off",
      }),
      item({
        id: "i-code",
        message_id: "m-5",
        thread_id: "t-a1",
        title: "Check line 12",
        created_at_ms: T0 - 1,
      }),
    ];
    const { user, openThread } = setup(
      "inbox",
      twoAnchorSnapshot("chat-a", "t-a"),
    );

    await user.click(
      screen.getByRole("button", { name: "Open: Row 3 looks off" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", tableAnchor);
    await vi.waitFor(() =>
      expect(mocks.markRead).toHaveBeenCalledWith("chat-a", "i-table"),
    );

    await user.click(
      screen.getByRole("button", { name: "Open: Check line 12" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", codeAnchor);
    await vi.waitFor(() =>
      expect(mocks.markRead).toHaveBeenCalledWith("chat-a", "i-code"),
    );
    expect(mocks.markRead).toHaveBeenCalledTimes(2);
  });

  it("refuses a missing or mismatched same-chat thread without marking it read", async () => {
    mocks.inbox.items = [
      item({
        id: "i-gone",
        message_id: "m-5",
        thread_id: "t-gone",
        title: "Revoked thread",
      }),
      item({
        id: "i-moved",
        message_id: "m-6",
        thread_id: "t-a1",
        title: "Wrong message",
        created_at_ms: T0 - 1,
      }),
    ];
    const { user, openThread } = setup(
      "inbox",
      twoAnchorSnapshot("chat-a", "t-a"),
    );

    await user.click(
      screen.getByRole("button", { name: "Open: Revoked thread" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "That thread is not available to you in this chat any more.",
    );
    await user.click(
      screen.getByRole("button", { name: "Open: Wrong message" }),
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      "That thread is not available to you in this chat any more.",
    );
    expect(openThread).not.toHaveBeenCalled();
    expect(mocks.markRead).not.toHaveBeenCalled();
  });

  it("keeps the item unread and drops the jump when access is refused", async () => {
    mocks.navigate.mockResolvedValue(false);
    mocks.inbox.items = [
      item({
        id: "i-x",
        chat_id: "chat-b",
        message_id: "m-9",
        title: "Review eval.py",
      }),
    ];
    const { user } = setup("inbox", snapshot());

    await user.click(
      screen.getByRole("button", { name: "Open: Review eval.py" }),
    );

    await vi.waitFor(() => expect(mocks.navigate).toHaveBeenCalled());
    expect(mocks.markRead).not.toHaveBeenCalled();
    const landed = vi.fn();
    renderHook(() =>
      useInboxJumpConsumer(
        "chat-b",
        "u-me",
        landed,
        snapshot({ chat_id: "chat-b" }),
      ),
    );
    expect(landed).not.toHaveBeenCalled();
    expect(mocks.markRead).not.toHaveBeenCalled();
  });

  it("drops a pending jump when another account takes over the session", async () => {
    mocks.navigate.mockReturnValue(new Promise<boolean>(() => undefined));
    mocks.inbox.items = [
      item({
        id: "i-x",
        chat_id: "chat-b",
        message_id: "m-9",
        title: "Review eval.py",
      }),
    ];
    const { user } = setup("inbox", snapshot());
    await user.click(
      screen.getByRole("button", { name: "Open: Review eval.py" }),
    );

    const other: Actor = { id: "u-other", name: "Otto", kind: "user" };
    const intruder = vi.fn();
    renderHook(() =>
      useInboxJumpConsumer(
        "chat-b",
        "u-other",
        intruder,
        snapshot({ chat_id: "chat-b", me: other }),
      ),
    );
    const owner = vi.fn();
    renderHook(() =>
      useInboxJumpConsumer(
        "chat-b",
        "u-me",
        owner,
        snapshot({ chat_id: "chat-b" }),
      ),
    );
    expect(intruder).not.toHaveBeenCalled();
    expect(owner).not.toHaveBeenCalled();
  });

  it("marks every visible unread item read through its owning chat", async () => {
    mocks.inbox.items = [
      item({ id: "i-1", title: "One" }),
      item({ id: "i-2", chat_id: "chat-b", title: "Two" }),
    ];
    const { user } = setup("inbox", snapshot());

    await user.click(screen.getByRole("button", { name: "Mark all read" }));

    await vi.waitFor(() => expect(mocks.markRead).toHaveBeenCalledTimes(2));
    expect(mocks.markRead).toHaveBeenCalledWith("chat-a", "i-1");
    expect(mocks.markRead).toHaveBeenCalledWith("chat-b", "i-2");
  });

  it("follows, unfollows and marks threads seen", async () => {
    const followed = thread(
      "t-1",
      "m-1",
      [reply("r-1", ann, "Which checkpoint are we evaluating?", T0)],
      { following: true, unread: 1 },
    );
    const quiet = thread("t-2", "m-2", [reply("r-2", bob, "Ship it", T0)], {
      unread: 2,
    });
    const { user, send, openThread } = setup(
      "inbox",
      snapshot({ threads: [followed, quiet] }),
    );
    const region = screen.getByRole("region", {
      name: "Followed and unread threads",
    });

    await user.click(
      within(region).getByRole("button", {
        name: "Mark seen: Which checkpoint are we evaluating?",
      }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "seen",
      thread_id: "t-1",
      all: true,
    });

    await user.click(
      within(region).getByRole("button", {
        name: "Unfollow thread: Which checkpoint are we evaluating?",
      }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "follow",
      thread_id: "t-1",
      following: false,
    });

    await user.click(
      within(region).getByRole("button", { name: "Follow thread: Ship it" }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "follow",
      thread_id: "t-2",
      following: true,
    });

    await user.click(
      within(region).getByRole("button", { name: "Open thread: Ship it" }),
    );
    expect(openThread).toHaveBeenCalledWith("m-2", undefined);
  });

  it("tags statuses with their tone for the scoped contrast styles", () => {
    mocks.inbox.items = [
      item({ id: "i-review", kind: "review", title: "Check eval.py" }),
    ];
    setup("inbox", snapshot());

    const region = screen.getByRole("region", { name: "Inbox" });
    expect(within(region).getByText("1 unread")).toHaveAttribute(
      "data-tone",
      "accent",
    );
    expect(within(region).getByText("Review")).toHaveAttribute(
      "data-tone",
      "accent",
    );
  });

  it("shows inbox errors with a retry instead of stale certainty", async () => {
    mocks.inbox.error = "Inbox request failed";
    const { user } = setup("inbox", snapshot());
    expect(screen.getByRole("alert")).toHaveTextContent("Inbox request failed");
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(mocks.refresh).toHaveBeenCalled();
  });

  it("shows a timed-out read as unavailable, not as an empty inbox", async () => {
    mocks.inbox.error = "Loading the inbox timed out after 60 s.";
    const { user } = setup(
      "inbox",
      snapshot({
        threads: [
          thread("t-1", "m-1", [reply("r-1", ann, "Which checkpoint?", T0)], {
            unread: 1,
          }),
        ],
      }),
    );
    const region = screen.getByRole("region", { name: "Inbox" });

    expect(within(region).getByRole("alert")).toHaveTextContent(
      "Inbox unavailable",
    );
    expect(within(region).queryByText("0 unread")).toBeNull();
    expect(within(region).queryByText("No unread items")).toBeNull();
    await user.click(screen.getByRole("radio", { name: "All" }));
    expect(within(region).queryByText("Inbox is empty")).toBeNull();
    expect(
      within(
        screen.getByRole("region", { name: "Followed and unread threads" }),
      ).getByText("1 unread"),
    ).toBeInTheDocument();
    await user.click(within(region).getByRole("button", { name: "Retry" }));
    expect(mocks.refresh).toHaveBeenCalledTimes(1);
  });

  it("shows a pending read as loading, not as zero unread", () => {
    mocks.inbox.loading = true;
    setup("inbox", snapshot());
    const region = screen.getByRole("region", { name: "Inbox" });

    expect(within(region).getByText("Loading inbox")).toBeInTheDocument();
    expect(within(region).queryByText("0 unread")).toBeNull();
    expect(within(region).queryByText("No unread items")).toBeNull();
  });

  it("keeps cached rows after a failed refresh without calling filtered views empty", async () => {
    mocks.inbox.error = "504 Gateway Timeout";
    mocks.inbox.items = [
      item({
        id: "i-old",
        chat_id: "chat-b",
        title: "Old elsewhere",
        read: true,
      }),
    ];
    const { user } = setup("inbox", snapshot());
    const region = screen.getByRole("region", { name: "Inbox" });

    expect(within(region).queryByText("0 unread")).toBeNull();
    expect(within(region).queryByText("No unread items")).toBeNull();
    await user.click(screen.getByRole("radio", { name: "All" }));
    expect(
      within(region).getByRole("button", { name: "Open: Old elsewhere" }),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: "This chat" }));
    expect(within(region).queryByText("Inbox is empty")).toBeNull();
    expect(
      within(region).getByRole("button", { name: "Retry" }),
    ).toBeInTheDocument();
  });

  it("still reports a genuinely empty inbox after a successful read", async () => {
    const { user } = setup("inbox", snapshot());
    const region = screen.getByRole("region", { name: "Inbox" });

    expect(within(region).getByText("0 unread")).toBeInTheDocument();
    expect(within(region).getByText("No unread items")).toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: "All" }));
    expect(within(region).getByText("Inbox is empty")).toBeInTheDocument();
  });
});

describe("Catch up", () => {
  function busySnapshot(): Snapshot {
    return snapshot({
      agents: [{ id: fern.id, name: fern.name, kind: "agent", status: "idle" }],
      threads: [
        thread(
          "t-1",
          "m-1",
          [
            reply("r-old", ann, "Start training", T0),
            reply("r-new1", bob, "Restarted at 16:50", T0 + 60_000),
            reply(
              "r-new2",
              fern,
              "Evaluating checkpoint ckpt-50",
              T0 + 120_000,
              {
                run_id: "run-1",
              },
            ),
          ],
          { following: true, unread: 2 },
        ),
        thread("t-2", "m-2", [reply("r-2", ann, "Eval plan", T0 - 5_000)]),
      ],
      decisions: [
        {
          id: "d-new",
          message_id: "m-1",
          body: "Evaluate ckpt-50 on heldout",
          author: ann,
          sources: ["r-new2"],
          scope: "chat",
          status: "accepted",
          created_at_ms: T0 + 90_000,
        },
        {
          id: "d-old",
          message_id: "m-1",
          body: "Old decision",
          author: ann,
          sources: [],
          scope: "chat",
          status: "accepted",
          created_at_ms: T0 - 1_000,
        },
        {
          id: "d-rej",
          message_id: "m-2",
          body: "Use the dev set",
          author: bob,
          sources: ["r-2"],
          scope: "thread",
          status: "rejected",
          created_at_ms: T0 + 100_000,
        },
      ],
      questions: [
        {
          id: "q-vote",
          message_id: "m-2",
          body: "Which eval set?",
          author: ann,
          options: ["heldout", "dev"],
          policy: "majority",
          voters: [me.id, ann.id],
          votes: { [ann.id]: 0 },
          status: "open",
          created_at_ms: T0 + 30_000,
        },
        {
          id: "q-tie",
          message_id: "m-2",
          body: "Learning rate?",
          author: bob,
          options: ["A", "B"],
          policy: "majority",
          voters: [ann.id, bob.id],
          votes: { [ann.id]: 0, [bob.id]: 1 },
          status: "tie",
          created_at_ms: T0 + 40_000,
        },
      ],
      runs: [
        {
          id: "run-a",
          thread_id: "t-2",
          question_id: "r-2",
          requester_id: me.id,
          status: "waiting",
          mode: "independent",
          models: ["model-x"],
          turns: 1,
          turn_cap: 100,
          approval: {
            id: "ap-1",
            text: "Run python eval.py",
            owner_id: me.id,
            can_take_over: false,
          },
        },
      ],
      assignments: [
        {
          id: "a-block",
          message_id: "m-2",
          body: "GPU quota exhausted",
          author: ann,
          assignee: bob,
          kind: "blocker",
          status: "pending",
          created_at_ms: T0 + 10_000,
        },
      ],
    });
  }

  it("summarizes authorized activity since this member's cursor with links", async () => {
    mocks.inbox.items = [
      item({
        id: "i-q",
        kind: "question",
        message_id: "m-2",
        title: "Vote: which eval set?",
        created_at_ms: T0 + 30_000,
      }),
      item({ id: "i-other", chat_id: "chat-b", title: "Elsewhere" }),
      item({ id: "i-done", title: "Seen before", read: true }),
    ];
    const { user, openThread } = setup("recap", busySnapshot());

    const region = screen.getByRole("region", { name: "Catch up" });
    expect(within(region).getByRole("status")).toHaveTextContent(
      /^Since .+: 2 new replies in 1 thread, 2 decisions, 3 blockers, 2 disagreements\.$/,
    );

    const blockers = screen.getByRole("region", { name: "Blockers" });
    expect(
      within(blockers).getByText("Approval needed: Run python eval.py"),
    ).toBeInTheDocument();
    expect(within(blockers).getByText("Which eval set?")).toBeInTheDocument();
    expect(
      within(blockers).getByText("GPU quota exhausted"),
    ).toBeInTheDocument();

    const disagreements = screen.getByRole("region", { name: "Disagreements" });
    expect(
      within(disagreements).getByText("Learning rate?"),
    ).toBeInTheDocument();
    expect(within(disagreements).getByText("A: 1 · B: 1")).toBeInTheDocument();
    expect(
      within(disagreements).getByText("Use the dev set"),
    ).toBeInTheDocument();

    const decisions = screen.getByRole("region", { name: "Decisions" });
    expect(
      within(decisions).getByText("Evaluate ckpt-50 on heldout"),
    ).toBeInTheDocument();
    expect(within(decisions).queryByText("Old decision")).toBeNull();

    const work = screen.getByRole("region", { name: "Completed work" });
    expect(within(work).getByText(/fern-27 answered in/)).toBeInTheDocument();

    const replies = screen.getByRole("region", { name: "New replies" });
    expect(within(replies).getByText("2 new replies")).toBeInTheDocument();

    const forYou = screen.getByRole("region", { name: "For you" });
    expect(
      within(forYou).getByText("Vote: which eval set?"),
    ).toBeInTheDocument();
    expect(within(forYou).queryByText("Elsewhere")).toBeNull();
    expect(
      screen.getByText(/1 unread item in other chats/),
    ).toBeInTheDocument();

    await user.click(
      within(decisions).getByRole("button", {
        name: "Open: Evaluate ckpt-50 on heldout",
      }),
    );
    expect(openThread).toHaveBeenCalledWith("m-1");
  });

  it("advances only this member's cursors when they mark caught up", async () => {
    mocks.inbox.items = [
      item({ id: "i-q", kind: "question", message_id: "m-2", title: "Vote" }),
      item({ id: "i-other", chat_id: "chat-b", title: "Elsewhere" }),
    ];
    const { user, send } = setup("recap", busySnapshot());

    await user.click(screen.getByRole("button", { name: "Mark caught up" }));

    await vi.waitFor(() =>
      expect(mocks.markRead).toHaveBeenCalledWith("chat-a", "i-q"),
    );
    expect(send).toHaveBeenCalledWith({
      type: "seen",
      thread_id: "t-1",
      all: true,
    });
    expect(send).toHaveBeenCalledTimes(1);
    expect(mocks.markRead).toHaveBeenCalledTimes(1);
  });

  it("opens catch-up entries in their exact artifact thread", async () => {
    const base = twoAnchorSnapshot("chat-a", "t-a");
    const snap: Snapshot = {
      ...base,
      threads: base.threads.map((entry) =>
        entry.id === "t-a1" ? { ...entry, unread: 1 } : entry,
      ),
      decisions: [
        {
          id: "d-table",
          message_id: "m-5",
          body: "Drop row 3 from the results",
          author: ann,
          sources: ["t-ar2"],
          scope: "thread",
          status: "accepted",
          created_at_ms: T0 + 5_000,
        },
      ],
    };
    mocks.inbox.items = [
      item({
        id: "i-table",
        message_id: "m-5",
        thread_id: "t-a2",
        title: "Ann replied on row 3",
        created_at_ms: T0 + 500,
      }),
      item({
        id: "i-gone",
        message_id: "m-5",
        thread_id: "t-gone",
        title: "Revoked thread reply",
        created_at_ms: T0 + 600,
      }),
    ];
    const { user, openThread } = setup("recap", snap);

    const replies = screen.getByRole("region", { name: "New replies" });
    await user.click(
      within(replies).getByRole("button", {
        name: "Open: Code · L12",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", codeAnchor);

    const decisions = screen.getByRole("region", { name: "Decisions" });
    await user.click(
      within(decisions).getByRole("button", {
        name: "Open: Drop row 3 from the results",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", tableAnchor);

    const forYou = screen.getByRole("region", { name: "For you" });
    await user.click(
      within(forYou).getByRole("button", {
        name: "Open: Ann replied on row 3",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", tableAnchor);
    expect(
      within(forYou).queryByRole("button", {
        name: "Open: Revoked thread reply",
      }),
    ).toBeNull();
    expect(
      within(forYou).getByText(
        "That thread is not available to you in this chat any more.",
      ),
    ).toBeInTheDocument();
    expect(openThread).toHaveBeenCalledTimes(3);
  });

  it("opens assignment entries in the artifact thread they were made on", async () => {
    const { user, openThread } = setup(
      "recap",
      snapshot({
        assignments: [
          {
            id: "a-code",
            message_id: "m-5",
            anchor: codeAnchor,
            body: "Fix the eval loop",
            author: ann,
            assignee: me,
            kind: "review",
            status: "pending",
            created_at_ms: T0 + 1_000,
          },
          {
            id: "a-plain",
            message_id: "m-6",
            body: "GPU quota exhausted",
            author: ann,
            assignee: bob,
            kind: "blocker",
            status: "pending",
            created_at_ms: T0 + 2_000,
          },
        ],
      }),
    );

    const blockers = screen.getByRole("region", { name: "Blockers" });
    await user.click(
      within(blockers).getByRole("button", { name: "Open: Fix the eval loop" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", codeAnchor);
    await user.click(
      within(blockers).getByRole("button", {
        name: "Open: GPU quota exhausted",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-6");
  });

  it("reports caught up when nothing is unread or open", () => {
    setup(
      "recap",
      snapshot({
        threads: [thread("t-1", "m-1", [reply("r-1", ann, "Hi", T0)])],
      }),
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "You're caught up — nothing new since your last visit.",
    );
    expect(
      screen.getByRole("button", { name: "Mark caught up" }),
    ).toBeDisabled();
  });

  it("does not claim caught up while the inbox is loading", () => {
    mocks.inbox.loading = true;
    setup("recap", snapshot());
    const region = screen.getByRole("region", { name: "Catch up" });

    expect(within(region).getByText("Loading catch-up")).toBeInTheDocument();
    expect(
      within(region).queryByText(/You're caught up|Nothing new/),
    ).toBeNull();
  });

  it("does not claim nothing new when the inbox read fails", () => {
    mocks.inbox.error = "Loading the inbox timed out after 60 s.";
    setup(
      "recap",
      snapshot({
        assignments: [
          {
            id: "a-block",
            message_id: "m-2",
            body: "GPU quota exhausted",
            author: ann,
            assignee: bob,
            kind: "blocker",
            status: "pending",
            created_at_ms: T0,
          },
        ],
      }),
    );
    const region = screen.getByRole("region", { name: "Catch up" });

    expect(
      within(region).queryByText(/You're caught up|Nothing new/),
    ).toBeNull();
    const alert = within(region).getByRole("alert");
    expect(alert).toHaveTextContent("Loading the inbox timed out after 60 s.");
    expect(alert).toHaveTextContent(/thread activity/);
    expect(
      within(screen.getByRole("region", { name: "Blockers" })).getByText(
        "GPU quota exhausted",
      ),
    ).toBeInTheDocument();
  });

  it("retries a failed inbox read from catch up", async () => {
    mocks.inbox.error = "Loading the inbox timed out after 60 s.";
    const { user } = setup("recap", snapshot());

    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(mocks.refresh).toHaveBeenCalledTimes(1);
  });

  it("keeps thread activity and cached items on a failed read without a thread-only claim", () => {
    mocks.inbox.error = "504 Gateway Timeout";
    mocks.inbox.items = [
      item({
        id: "i-q",
        kind: "question",
        title: "Vote: which eval set?",
        created_at_ms: T0 + 30_000,
      }),
    ];
    setup(
      "recap",
      snapshot({
        threads: [
          thread(
            "t-1",
            "m-1",
            [
              reply("r-1", ann, "Start training", T0),
              reply("r-2", bob, "Restarted", T0 + 60_000),
            ],
            { unread: 1 },
          ),
        ],
      }),
    );
    const region = screen.getByRole("region", { name: "Catch up" });

    expect(within(region).getByRole("status")).toHaveTextContent(
      /^Since .+: 1 new reply in 1 thread/,
    );
    expect(
      within(screen.getByRole("region", { name: "New replies" })).getByText(
        "1 new reply",
      ),
    ).toBeInTheDocument();
    expect(
      within(screen.getByRole("region", { name: "For you" })).getByText(
        "Vote: which eval set?",
      ),
    ).toBeInTheDocument();
    const alert = within(region).getByRole("alert");
    expect(alert).toHaveTextContent("504 Gateway Timeout");
    expect(alert).not.toHaveTextContent(/thread activity/);
  });
});

describe("Presence and work", () => {
  it("shows live participants, typing, jump and follow, and expires them", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    vi.setSystemTime(T0 + 100_000);
    const gus: Actor = { id: "u-gus", name: "Gus", kind: "user" };
    const { user, send, openThread } = setup(
      "presence",
      snapshot({
        members: [me, ann, bob, gus],
        threads: [
          thread("t-1", "m-1", [reply("r-1", ann, "Which checkpoint?", T0)]),
        ],
        presence: [
          { actor: ann, message_id: "m-1", typing: true, at_ms: T0 + 99_000 },
          { actor: bob, message_id: "m-2", typing: false, at_ms: T0 + 80_000 },
          { actor: gus, message_id: null, typing: false, at_ms: T0 + 50_000 },
          { actor: me, message_id: "m-1", typing: true, at_ms: T0 + 99_500 },
        ],
      }),
    );

    const here = screen.getByRole("list", { name: "Here now" });
    expect(within(here).getAllByRole("listitem")).toHaveLength(2);
    expect(within(here).getByText("Ann")).toBeInTheDocument();
    expect(within(here).getByText("Bob")).toBeInTheDocument();
    expect(within(here).queryByText("Gus")).toBeNull();
    expect(within(here).queryByText("Mia")).toBeNull();
    expect(screen.getByText("Ann is typing…")).toBeInTheDocument();
    expect(
      within(here).getByText("typing in “Which checkpoint?”"),
    ).toBeInTheDocument();
    expect(screen.getByText("1 participant went idle.")).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Jump to thread with Ann" }),
    );
    expect(openThread).toHaveBeenCalledWith("m-1");
    await user.click(
      screen.getByRole("button", { name: "Follow thread with Ann" }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "follow",
      thread_id: "t-1",
      following: true,
    });
    expect(
      screen.queryByRole("button", { name: "Follow thread with Bob" }),
    ).toBeNull();

    act(() => {
      vi.advanceTimersByTime(8_000);
    });
    expect(screen.queryByText("Ann is typing…")).toBeNull();
    expect(
      within(here).getByText("viewing “Which checkpoint?”"),
    ).toBeInTheDocument();

    act(() => {
      vi.advanceTimersByTime(22_000);
    });
    expect(screen.queryByRole("list", { name: "Here now" })).toBeNull();
    expect(
      screen.getByText("No one else is here right now"),
    ).toBeInTheDocument();
  });

  it("warns about overlapping files and shows short work state", async () => {
    const { user, openThread } = setup(
      "presence",
      snapshot({
        agents: [
          {
            id: "a-fern",
            name: "fern-27",
            kind: "agent",
            status: "running",
            summary: "inspecting eval.py",
            files: ["src/eval.py", "./README.md"],
          },
          {
            id: "a-otter",
            name: "otter-41",
            kind: "agent",
            status: "idle",
            files: ["src\\eval.py"],
          },
          {
            id: "a-lime",
            name: "lime-3",
            kind: "agent",
            status: "waiting",
            files: ["docs/x.md"],
          },
        ],
        threads: [
          thread("t-9", "m-9", [reply("r-9", ann, "Compare runs", T0)]),
        ],
        runs: [
          {
            id: "run-9",
            thread_id: "t-9",
            question_id: "r-9",
            requester_id: ann.id,
            status: "waiting",
            mode: "discussion",
            models: ["model-x", "model-y"],
            turns: 4,
            turn_cap: 100,
            approval: {
              id: "ap",
              text: "rm -rf out",
              owner_id: ann.id,
              can_take_over: true,
            },
          },
        ],
      }),
    );

    const overlaps = screen.getByRole("region", { name: "Overlap warnings" });
    expect(within(overlaps).getByText("src/eval.py")).toBeInTheDocument();
    expect(within(overlaps).getByText("fern-27, otter-41")).toBeInTheDocument();
    expect(within(overlaps).queryByText("docs/x.md")).toBeNull();

    const work = screen.getByRole("region", { name: "Agent work" });
    expect(within(work).getByText("inspecting eval.py")).toBeInTheDocument();
    expect(
      within(work).getByText("Waiting · 4/100 turns · model-x, model-y"),
    ).toBeInTheDocument();
    expect(
      within(work).getByText("Waiting for approval from Ann"),
    ).toBeInTheDocument();
    await user.click(
      within(work).getByRole("button", {
        name: "Open run thread: Compare runs",
      }),
    );
    expect(openThread).toHaveBeenCalledWith("m-9", undefined);
  });
});

describe("Run summaries", () => {
  /** One thread per ask; its only reply is the question. */
  function asks(
    entries: [string, Partial<Run>][],
    extra: Partial<Thread> = {},
  ) {
    return {
      threads: entries.map(([body], i) =>
        thread(`t-${i}`, `m-${i}`, [reply(`r-${i}`, ann, body, T0)], extra),
      ),
      runs: entries.map(
        ([, overrides], i): Run => ({
          id: `run-${i}`,
          thread_id: `t-${i}`,
          question_id: `r-${i}`,
          requester_id: ann.id,
          status: "running",
          mode: "independent",
          models: ["model-x"],
          turns: 0,
          turn_cap: 100,
          ...overrides,
        }),
      ),
    };
  }

  it("describes active asks by who answers, without a solo turn budget", () => {
    setup(
      "presence",
      snapshot({
        agents: [
          { id: "a-fern", name: "fern-27", kind: "agent", status: "running" },
        ],
        ...asks([
          ["Solo ask", {}],
          ["Named ask", { models: ["agent:a-fern"] }],
          ["Stray ask", { models: ["agent:a-gone"] }],
        ]),
      }),
    );
    const list = screen.getByRole("list", { name: "Active asks" });
    for (const text of [
      "Running · model-x",
      "Running · @fern-27",
      "Running · existing agent",
    ])
      expect(within(list).getByText(text)).toBeInTheDocument();
    expect(list).not.toHaveTextContent(/\/100|turns|agent:|a-gone/);
  });

  it("recaps a limited solo ask without a discussion turn count", () => {
    setup(
      "recap",
      snapshot(
        asks(
          [
            [
              "Profile the eval",
              {
                status: "limited",
                detail: "model-x #1 hit the context limit.",
              },
            ],
            [
              "Compare runs",
              {
                status: "limited",
                mode: "discussion",
                models: ["model-x", "model-y"],
                turns: 4,
                turn_cap: 4,
              },
            ],
          ],
          { unread: 1 },
        ),
      ),
    );
    const region = screen.getByRole("region", { name: "Disagreements" });
    for (const text of [
      "Ask in “Profile the eval” reached a limit",
      "model-x #1 hit the context limit.",
      "Discussion in “Compare runs” stopped at 4/4 turns without agreement",
    ])
      expect(within(region).getByText(text)).toBeInTheDocument();
    expect(region).not.toHaveTextContent("0/100");
  });
});

describe("Experts", () => {
  const anchor = {
    kind: "code",
    resource: "src/eval.py",
    revision: "abc123",
    selection: "L10-L20",
  };
  const chartAnchor = {
    kind: "chart_point",
    resource: "loss.png",
    revision: "r7",
    selection: "step 400",
  };

  function expertSnapshot(): Snapshot {
    return snapshot({
      agents: [
        {
          id: "a-fern",
          name: "fern-27",
          kind: "agent",
          status: "running",
          summary: "inspecting eval.py",
          files: ["src/eval.py"],
        },
        {
          id: "a-otter",
          name: "otter-41",
          kind: "agent",
          status: "idle",
          summary: "frontend styles",
        },
      ],
      threads: [
        thread(
          "t-1",
          "m-1",
          [
            reply("r-1", ann, "The eval checkpoint is ckpt-50", T0 + 1_000),
            reply("r-2", bob, "lunch?", T0 + 2_000),
          ],
          { anchor },
        ),
        thread(
          "t-1b",
          "m-1",
          [reply("r-3", bob, "Loss spikes here", T0 + 2_500)],
          { anchor: chartAnchor },
        ),
      ],
      decisions: [
        {
          id: "d-1",
          message_id: "m-1",
          body: "Evaluate with heldout eval set",
          author: ann,
          sources: ["r-1"],
          scope: "chat",
          status: "accepted",
          created_at_ms: T0 + 3_000,
        },
      ],
    });
  }

  const expertHistory = history([
    historyChat("chat-a", "Dataset change", { alias: "heavy-2" }),
    historyChat("chat-c", "Eval harness rewrite", {
      authors: [{ id: "u-zed", name: "Zed" }],
    }),
    historyChat("chat-t", "Eval trace", { link_type: "internal:memory" }),
  ]);

  it("ranks visible evidence with freshness and keeps the directory separate", async () => {
    const { user, openThread } = setup("experts", expertSnapshot(), {
      chats: expertHistory,
    });
    expect(
      screen.getByText(/Search a topic to rank people/),
    ).toBeInTheDocument();

    await user.type(
      screen.getByRole("searchbox", { name: "Search experts and prior work" }),
      "eval",
    );

    const ranked = screen.getByRole("list", { name: "Ranked experts" });
    const names = within(ranked)
      .getAllByRole("listitem")
      .filter((row) => row.parentElement === ranked)
      .map((row) => row.querySelector("p")?.textContent);
    expect(names).toEqual(["Ann", "Zed", "fern-27"]);
    expect(
      within(ranked).getByRole("button", { name: "Mention Ann" }),
    ).toBeInTheDocument();
    expect(
      within(ranked).getByRole("button", { name: "Ask fern-27" }),
    ).toBeInTheDocument();
    expect(within(ranked).getByText("Not in this chat")).toBeInTheDocument();
    expect(within(ranked).queryByText(/Eval trace/)).toBeNull();
    expect(within(ranked).getAllByText(/Last relevant activity/)).toHaveLength(
      2,
    );

    await user.click(
      within(ranked).getByRole("button", {
        name: "Open evidence: Accepted decision: Evaluate with heldout eval set",
      }),
    );
    // The decision cites r-1, which lives in the code artifact thread.
    expect(openThread).toHaveBeenCalledWith("m-1", anchor);
    await user.click(
      within(ranked).getByRole("button", {
        name: "Open chat: Eval harness rewrite",
      }),
    );
    expect(mocks.navigate).toHaveBeenCalledWith("refact://chat/chat-c", {
      chatId: "chat-a",
    });

    const directory = screen.getByRole("region", { name: "Project agents" });
    expect(within(directory).getByText("fern-27")).toBeInTheDocument();
    expect(within(directory).queryByText("otter-41")).toBeNull();
  });

  it("opens completed assignment evidence in its artifact thread", async () => {
    const { user, openThread } = setup(
      "experts",
      snapshot({
        assignments: [
          {
            id: "a-table",
            message_id: "m-5",
            anchor: tableAnchor,
            body: "Recheck the eval table",
            author: me,
            assignee: ann,
            kind: "review",
            status: "done",
            created_at_ms: T0 + 1_000,
          },
          {
            id: "a-plain",
            message_id: "m-6",
            body: "Summarize eval results",
            author: me,
            assignee: bob,
            kind: "request",
            status: "replied",
            created_at_ms: T0 + 2_000,
            reply: "Heldout looks fine",
          },
        ],
      }),
      { chats: expertHistory },
    );
    await user.type(
      screen.getByRole("searchbox", { name: "Search experts and prior work" }),
      "eval",
    );

    const ranked = screen.getByRole("list", { name: "Ranked experts" });
    await user.click(
      within(ranked).getByRole("button", {
        name: "Open evidence: Completed review: Recheck the eval table",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-5", tableAnchor);
    await user.click(
      within(ranked).getByRole("button", {
        name: "Open evidence: Answered request: Summarize eval results",
      }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m-6");
  });

  it("previews exactly what an agent request sends, then returns to the thread", async () => {
    const { user, send, openThread } = setup("experts", expertSnapshot(), {
      chats: expertHistory,
    });
    const directory = screen.getByRole("region", { name: "Project agents" });
    await user.click(
      within(directory).getByRole("button", { name: "Ask fern-27" }),
    );

    const composer = screen.getByRole("region", { name: "Request to fern-27" });
    const box = within(composer).getByRole("textbox", {
      name: "Question for fern-27",
    });
    await user.type(box, "Which checkpoint are we evaluating?  ");
    const context = within(composer).getByRole("combobox", {
      name: "Artifact context",
    });
    expect(context).toHaveValue("");
    expect(
      within(context)
        .getAllByRole("option")
        .map((option) => option.textContent),
    ).toEqual([
      "None (message only)",
      "code · src/eval.py @ abc123 · L10-L20",
      "chart_point · loss.png @ r7 · step 400",
    ]);
    await user.click(
      within(composer).getByRole("button", { name: "Review request" }),
    );
    expect(send).not.toHaveBeenCalled();

    let preview = screen.getByRole("region", { name: "Request preview" });
    expect(
      within(preview).getByText("No artifact attached"),
    ).toBeInTheDocument();
    expect(
      within(preview).getByText(
        "This message's thread: everyone with access to this chat (Mia, Ann, Bob).",
      ),
    ).toBeInTheDocument();

    await user.click(
      within(preview).getByRole("button", { name: "Edit request" }),
    );
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Artifact context" }),
      "t-1b",
    );
    await user.click(screen.getByRole("button", { name: "Review request" }));

    preview = screen.getByRole("region", { name: "Request preview" });
    expect(
      within(preview).getByText("fern-27 · agent · Running"),
    ).toBeInTheDocument();
    expect(preview.querySelector("blockquote")?.textContent).toBe(
      "Which checkpoint are we evaluating?",
    );
    expect(
      within(preview).getByText("Source chat heavy-2 · message m-1"),
    ).toBeInTheDocument();
    expect(
      within(preview).getByText(
        "Artifact chart_point · loss.png @ r7 · step 400",
      ),
    ).toBeInTheDocument();
    expect(
      within(preview).getByText(/no transcript, thread history/),
    ).toBeInTheDocument();
    expect(
      within(preview).getByText(
        "This artifact thread: everyone with access to this chat (Mia, Ann, Bob).",
      ),
    ).toBeInTheDocument();

    await user.click(
      within(preview).getByRole("button", { name: "Send to fern-27" }),
    );

    expect(send).toHaveBeenCalledWith({
      type: "ask",
      message_id: "m-1",
      body: "Which checkpoint are we evaluating?",
      agent_id: "a-fern",
      anchor: chartAnchor,
    });
    await vi.waitFor(() =>
      expect(openThread).toHaveBeenCalledWith("m-1", chartAnchor),
    );
    expect(
      screen.queryByRole("region", { name: "Request preview" }),
    ).toBeNull();
  });

  it("sends a message-only agent request when no artifact is chosen", async () => {
    const { user, send, openThread } = setup("experts", expertSnapshot(), {
      chats: expertHistory,
    });
    await user.click(
      within(screen.getByRole("region", { name: "Project agents" })).getByRole(
        "button",
        { name: "Ask fern-27" },
      ),
    );
    await user.type(
      screen.getByRole("textbox", { name: "Question for fern-27" }),
      "Status?",
    );
    await user.click(screen.getByRole("button", { name: "Review request" }));
    await user.click(screen.getByRole("button", { name: "Send to fern-27" }));

    expect(send).toHaveBeenCalledWith({
      type: "ask",
      message_id: "m-1",
      body: "Status?",
      agent_id: "a-fern",
    });
    await vi.waitFor(() => expect(openThread).toHaveBeenCalledWith("m-1"));
  });

  it("mentions a member through a reviewed thread reply", async () => {
    const { user, send } = setup("experts", expertSnapshot(), {
      chats: expertHistory,
    });
    await user.type(
      screen.getByRole("searchbox", { name: "Search experts and prior work" }),
      "eval",
    );
    await user.click(screen.getByRole("button", { name: "Mention Ann" }));
    const box = screen.getByRole("textbox", { name: "Question for Ann" });
    expect(box).toHaveValue("eval");
    await user.clear(box);
    await user.type(box, "Can you confirm the heldout split?");
    await user.click(screen.getByRole("button", { name: "Review request" }));
    expect(
      screen.getByText("Ann · chat member, notified in their inbox"),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Send to Ann" }));

    expect(send).toHaveBeenCalledWith({
      type: "reply",
      message_id: "m-1",
      body: "Can you confirm the heldout split?",
      mentions: ["u-ann"],
    });
  });

  it("requires an anchored message and keeps the draft when sending fails", async () => {
    const first = setup("experts", expertSnapshot(), {
      chats: expertHistory,
      messageId: "",
    });
    await first.user.click(screen.getByRole("button", { name: "Ask fern-27" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/Select a message/);
    await first.user.type(
      screen.getByRole("textbox", { name: "Question for fern-27" }),
      "Status?",
    );
    expect(
      screen.getByRole("button", { name: "Review request" }),
    ).toBeDisabled();
    first.unmount();

    const second = setup("experts", expertSnapshot(), { chats: expertHistory });
    second.send.mockRejectedValueOnce(new Error("fern-27 is not reachable"));
    await second.user.click(
      screen.getByRole("button", { name: "Ask fern-27" }),
    );
    await second.user.type(
      screen.getByRole("textbox", { name: "Question for fern-27" }),
      "Status?",
    );
    await second.user.click(
      screen.getByRole("button", { name: "Review request" }),
    );
    await second.user.click(
      screen.getByRole("button", { name: "Send to fern-27" }),
    );

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "fern-27 is not reachable",
    );
    expect(second.openThread).not.toHaveBeenCalled();
    expect(
      screen.getByRole("region", { name: "Request preview" }),
    ).toBeInTheDocument();
  });

  it("drops drafts and previews when the signed-in member changes", async () => {
    const snap = expertSnapshot();
    const { user, rerender, props } = setup("experts", snap, {
      chats: expertHistory,
    });
    await user.click(screen.getByRole("button", { name: "Ask fern-27" }));
    await user.type(
      screen.getByRole("textbox", { name: "Question for fern-27" }),
      "Private draft",
    );

    rerender(<Inbox {...props} snapshot={{ ...snap, me: ann }} />);

    expect(
      screen.queryByRole("textbox", { name: "Question for fern-27" }),
    ).toBeNull();
    expect(screen.queryByDisplayValue("Private draft")).toBeNull();
  });
});

describe("Thousands of project agents", () => {
  const COUNT = 3000;
  const LATE = "worker-2999";

  /** Synthetic directory: pairs share a file, so overlaps scale with it. */
  function manyAgents(): Agent[] {
    return Array.from({ length: COUNT }, (_, index) => ({
      id: `agent-${index}`,
      name: `worker-${String(index).padStart(4, "0")}`,
      kind: "agent" as const,
      status: index % 5 === 0 ? "running" : "idle",
      summary:
        index === COUNT - 1 ? "tuning the warmup schedule" : `task ${index}`,
      files: [
        `src/module_${index}.py`,
        `shared/pair_${Math.floor(index / 2)}.py`,
      ],
    }));
  }

  it("mounts one page of agent work and overlaps and searches the rest", async () => {
    const { user, container } = setup(
      "presence",
      snapshot({ agents: manyAgents() }),
    );
    const overlaps = screen.getByRole("region", { name: "Overlap warnings" });
    expect(
      within(overlaps).getByText(`Overlapping files (${COUNT / 2})`),
    ).toBeInTheDocument();
    expect(within(overlaps).getAllByRole("listitem")).toHaveLength(20);
    await user.click(
      within(overlaps).getByRole("button", { name: "Show more files" }),
    );
    expect(within(overlaps).getAllByRole("listitem")).toHaveLength(40);

    const work = screen.getByRole("region", { name: "Agent work" });
    const rows = () =>
      within(within(work).getByRole("list", { name: "Agents" })).getAllByRole(
        "listitem",
      );
    expect(rows()).toHaveLength(20);
    expect(
      within(work).getByText(`Showing 20 of ${COUNT} agents`),
    ).toBeInTheDocument();
    await user.click(
      within(work).getByRole("button", { name: "Show more agents" }),
    );
    expect(rows()).toHaveLength(40);
    expect(within(work).queryByText(LATE)).toBeNull();
    expect(container.querySelectorAll("li").length).toBeLessThan(100);

    const search = within(work).getByRole("searchbox", {
      name: "Search agent work",
    });
    await user.type(search, LATE);
    expect(rows()).toHaveLength(1);
    expect(within(work).getByText("1 matching agent")).toBeInTheDocument();
    expect(within(work).getByText("tuning the warmup schedule")).toBeVisible();
    await user.clear(search);
    await user.type(search, "no such agent");
    expect(
      within(work).getByText("No agent matches “no such agent”."),
    ).toBeInTheDocument();
  });

  it("mounts one page of the expert directory and asks a late agent found by search", async () => {
    const { user, container } = setup(
      "experts",
      snapshot({ agents: manyAgents() }),
    );
    const directory = screen.getByRole("region", { name: "Project agents" });
    const rows = () =>
      within(
        within(directory).getByRole("list", { name: "Agent directory" }),
      ).getAllByRole("listitem");
    expect(rows()).toHaveLength(20);
    expect(
      within(directory).getByText(`Showing 20 of ${COUNT} agents`),
    ).toBeInTheDocument();
    await user.click(
      within(directory).getByRole("button", { name: "Show more agents" }),
    );
    expect(rows()).toHaveLength(40);
    expect(container.querySelectorAll("li").length).toBeLessThan(100);

    await user.type(
      screen.getByRole("searchbox", { name: "Search experts and prior work" }),
      "warmup",
    );
    expect(rows()).toHaveLength(1);
    await user.click(
      within(directory).getByRole("button", { name: `Ask ${LATE}` }),
    );
    expect(
      screen.getByRole("region", { name: `Request to ${LATE}` }),
    ).toBeInTheDocument();
  });
});

describe("Inbox entry", () => {
  it("rejects unknown views instead of rendering demo state", () => {
    setup("simulated", snapshot());
    expect(screen.getByText("Unknown collaboration view")).toBeInTheDocument();
  });
});
