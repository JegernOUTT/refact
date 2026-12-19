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

const ALICE = { id: "alice", name: "Alice", kind: "user" as const };

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function renderTranscript() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  runtime.thread.messages = [
    { role: "user", content: "first question", message_id: "m1" },
    { role: "assistant", content: "first answer", message_id: "m2" },
    { role: "user", content: "second question", message_id: "m3" },
    { role: "assistant", content: "second answer", message_id: "m4" },
  ] as typeof runtime.thread.messages;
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
      return Promise.resolve(json(snapshot));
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
  return { ...view, posts };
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
});
