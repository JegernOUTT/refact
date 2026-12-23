import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  cleanup,
  createDefaultChatState,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import { ChatContent } from "./ChatContent";
import {
  CollaborationPanel,
  CollaborationProvider,
} from "../../features/Collaboration/Collaboration";
import type { Snapshot } from "../../features/Collaboration/types";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import type { ChatMessages } from "../../services/refact";

const ALICE = { id: "alice", name: "Alice", kind: "user" as const };

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

const MESSAGES: ChatMessages = [
  { role: "user", content: "first question", message_id: "m1" },
  { role: "assistant", content: "first answer", message_id: "m2" },
  { role: "user", content: "second question", message_id: "m3" },
  { role: "assistant", content: "second answer", message_id: "m4" },
];

function renderTranscript({ hold = false, messages = MESSAGES } = {}) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  runtime.thread.messages = messages;
  const snapshot: Snapshot = {
    chat_id: chatId,
    revision: 4,
    me: ALICE,
    members: [ALICE],
    agents: [],
    threads: [
      {
        id: "t1",
        message_id: "m2",
        anchor: null,
        replies: [
          {
            id: "r1",
            author: ALICE,
            body: "Which checkpoint?",
            created_at_ms: 1,
            mentions: [],
          },
        ],
        following: true,
        unread: 1,
      },
    ],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
  };
  const posts: Record<string, unknown>[] = [];
  // `hold` keeps the snapshot loading until `release()`.
  let release: () => void = () => undefined;
  const loaded = hold
    ? new Promise<void>((resolve) => {
        release = resolve;
      })
    : Promise.resolve();
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      if (!String(input).endsWith(`/v1/chats/${chatId}/collaboration`))
        return new Promise<Response>(() => undefined);
      if (init?.method === "POST") {
        const command = JSON.parse(String(init.body)) as Record<
          string,
          unknown
        >;
        if (command.type !== "presence") posts.push(command);
      }
      return loaded.then(() => json(snapshot));
    }),
  );
  const store = setUpStore({
    chat,
    config: { ...setUpStore().getState().config, host: "web", dev: true },
  });
  const onEditMessage = vi.fn();
  const view = render(
    <CollaborationProvider chatId={chatId} enabled quote={() => true} canQuote>
      <ChatContent
        onStopStreaming={() => undefined}
        onEditMessage={onEditMessage}
      />
      <CollaborationPanel />
    </CollaborationProvider>,
    { store },
  );
  return { ...view, posts, release: () => release() };
}

/** Direct collaboration controls of each message footer, transcript order. */
function directActions() {
  return screen.getAllByTestId("message-footer").map((footer) => ({
    footer,
    reply: within(footer).getByRole("button", { name: "Reply in thread" }),
    react: within(footer).getByRole("button", { name: "Add reaction" }),
  }));
}

async function openActions(
  user: ReturnType<typeof renderTranscript>["user"],
  index: number,
) {
  const triggers = screen.getAllByRole("button", { name: "Message actions" });
  await user.click(triggers[index]);
  return screen.findByRole("group", { name: "Message actions" });
}

describe("message collaboration in the transcript", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("leaves a finished step's table alone while the next step is written", async () => {
    const { store } = renderTranscript({
      messages: [
        { role: "user", content: "compare", message_id: "m1" },
        {
          role: "assistant",
          content: "| Run | Time |\n| --- | --- |\n| one | 3 s |",
          message_id: "m2",
        },
      ],
    });
    await screen.findByRole("button", { name: "Discuss table" });
    const table = screen.getByRole("table");
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: store.getState().chat.current_thread_id,
          seq: "1",
          type: "stream_started",
          message_id: "m3",
        }),
      );
    });
    expect(screen.getByRole("table")).toBe(table);
    expect(
      screen.getByRole("button", { name: "Discuss table" }),
    ).toBeInTheDocument();
  });

  it("locks the anchor and earlier rewinds, keeps later edits and Branch", async () => {
    const { user } = renderTranscript();
    await screen.findByRole("button", { name: "1 reply" });
    await waitFor(() =>
      expect(
        screen.getByText("first question").closest("[data-user-message]"),
      ).not.toHaveAttribute("data-editable"),
    );
    expect(
      screen.getByText("second question").closest("[data-user-message]"),
    ).toHaveAttribute("data-editable");
    expect(
      screen.getAllByRole("button", { name: "Message actions" }),
    ).toHaveLength(4);

    const anchor = await openActions(user, 1);
    expect(
      within(anchor).queryByRole("button", { name: "Delete message" }),
    ).toBeNull();
    expect(
      within(anchor).getByRole("button", { name: "Branch from here" }),
    ).toBeInTheDocument();
    expect(
      within(anchor).getByRole("button", { name: "Reply in thread" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("note")).toHaveTextContent("Anchors a discussion");
    await user.keyboard("{Escape}");

    const earlier = await openActions(user, 0);
    expect(
      within(earlier).queryByRole("button", { name: "Edit message" }),
    ).toBeNull();
    await user.keyboard("{Escape}");

    const later = await openActions(user, 2);
    expect(
      within(later).getByRole("button", { name: "Edit message" }),
    ).toBeInTheDocument();
  });

  it("opens the thread from its summary and reacts from the footer", async () => {
    const { user, posts } = renderTranscript();
    const summary = await screen.findByRole("button", { name: "1 reply" });
    expect(summary).toHaveAccessibleDescription("1 unread");
    expect(screen.getByRole("button", { name: "Team" })).toBeInTheDocument();

    const actions = await openActions(user, 3);
    await user.click(
      within(actions).getByRole("button", { name: "Add reaction" }),
    );
    const picker = await screen.findByRole("group", { name: "Reactions" });
    await user.click(within(picker).getByRole("button", { name: "🎉" }));
    await waitFor(() =>
      expect(posts).toContainEqual(
        expect.objectContaining({
          type: "react",
          message_id: "m4",
          emoji: "🎉",
          add: true,
        }),
      ),
    );
    await user.keyboard("{Escape}");

    await user.click(summary);
    const thread = await screen.findByRole("region", { name: "Thread" });
    expect(
      within(thread).getByRole("article", { name: "Reply from Alice" }),
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(posts).toContainEqual(
        expect.objectContaining({
          type: "seen",
          thread_id: "t1",
          through_reply_id: "r1",
        }),
      ),
    );
  });

  it("replies and reacts directly on committed user and assistant messages", async () => {
    const { user, posts } = renderTranscript();
    await screen.findByRole("button", { name: "1 reply" });
    const rows = directActions();
    expect(rows.map(({ reply }) => reply.dataset.collabReply)).toEqual([
      "m1",
      "m2",
      "m3",
      "m4",
    ]);
    for (const { reply, react } of rows) {
      expect(reply).toHaveAttribute("data-collab-trigger", "");
      expect(reply.textContent).toBe("");
      expect(reply.querySelector("svg")).toBeInTheDocument();
      expect(reply).toBeEnabled();
      expect(react).toBeEnabled();
    }
    expect(screen.queryByRole("group", { name: "Message actions" })).toBeNull();

    await user.click(rows[3].react);
    const picker = await screen.findByRole("group", { name: "Reactions" });
    await user.click(within(picker).getByRole("button", { name: "🎉" }));
    await waitFor(() =>
      expect(posts).toContainEqual(
        expect.objectContaining({
          type: "react",
          message_id: "m4",
          emoji: "🎉",
          add: true,
        }),
      ),
    );
    await waitFor(() =>
      expect(screen.queryByRole("group", { name: "Reactions" })).toBeNull(),
    );
    expect(rows[3].react).toHaveFocus();

    await user.click(rows[2].reply);
    const thread = await screen.findByRole("region", { name: "Thread" });
    expect(within(thread).getByText("second question")).toBeInTheDocument();
    expect(within(thread).getByText(/No replies yet/)).toBeInTheDocument();
    await user.click(
      within(thread).getByRole("button", { name: "Close thread" }),
    );
    await waitFor(() =>
      expect(screen.queryByRole("region", { name: "Thread" })).toBeNull(),
    );
    await waitFor(() => expect(rows[2].reply).toHaveFocus());
    expect(posts.filter((post) => post.type === "react")).toHaveLength(1);
  });

  it("offers Reply while the snapshot loads and reactions once it is ready", async () => {
    const { user, release } = renderTranscript({ hold: true });
    await waitFor(() => expect(directActions()).toHaveLength(4));
    for (const { reply, react } of directActions()) {
      expect(reply).toBeEnabled();
      expect(react).toBeDisabled();
    }
    await user.click(directActions()[0].react);
    expect(screen.queryByRole("group", { name: "Reactions" })).toBeNull();

    release();
    await screen.findByRole("button", { name: "1 reply" });
    await waitFor(() => {
      for (const { react } of directActions()) expect(react).toBeEnabled();
    });
    await user.click(directActions()[0].react);
    expect(
      await screen.findByRole("group", { name: "Reactions" }),
    ).toBeInTheDocument();
  });
});
