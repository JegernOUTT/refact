import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  act as testingAct,
  cleanup,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { applyChatEvent } from "../Chat/Thread/actions";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { createDefaultChatState, render } from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import {
  CollaborationPanel,
  CollaborationProvider,
  CommittedAnchor,
  ReactionPicker,
  useCollaborationContext,
  useMessageCollaboration,
  usePublishCommitted,
  useRegisterBranch,
} from "./Collaboration";
import {
  createRewindGuard,
  findThread,
  formatElapsed,
  liveMentions,
  maskInertText,
  reactionGroups,
  referencedParticipants,
  sameAnchor,
} from "./shared";
import type { Agent, Run, Snapshot } from "./types";

const act = testingAct as typeof domAct;

// The setup file already loaded the app graph; mock fresh copies.
vi.hoisted(() => vi.resetModules());
vi.mock("../../hooks/useCapsForToolUse", () => ({
  useCapsForToolUse: () => ({
    usableModels: ["gpt-a", "gpt-b"],
    currentModel: "gpt-a",
  }),
}));

// The reference picker has its own suite; keep this one about threads.
vi.mock("./ReferencePicker", () => ({
  ReferencePicker: () => null,
}));

const ALICE = { id: "alice", name: "Alice", kind: "user" as const };
const BOB = { id: "bob", name: "Bob", kind: "user" as const };

function baseSnapshot(chatId: string, extra: Partial<Snapshot> = {}): Snapshot {
  return {
    chat_id: chatId,
    revision: 1,
    me: ALICE,
    members: [ALICE, BOB],
    agents: [
      {
        id: "agent-fern",
        name: "fern-27",
        kind: "agent",
        status: "running",
        summary: "inspecting eval.py",
      },
    ],
    threads: [],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...extra,
  };
}

type Posted = Record<string, unknown>;

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function installServer(chatId: string, initial: Snapshot) {
  const state = { snapshot: initial };
  const posts: Posted[] = [];
  const presence: Posted[] = [];
  const respond: { next?: (command: Posted) => Response | Snapshot } = {};
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (!url.endsWith(`/v1/chats/${chatId}/collaboration`))
        return new Promise<Response>(() => undefined);
      if ((init?.method ?? "GET") === "GET")
        return Promise.resolve(json(state.snapshot));
      const command = JSON.parse(String(init?.body)) as Posted;
      if (command.type === "presence") {
        presence.push(command);
        return Promise.resolve(json(state.snapshot));
      }
      posts.push(command);
      const answer = respond.next?.(command) ?? state.snapshot;
      if (answer instanceof Response) return Promise.resolve(answer);
      state.snapshot = answer;
      return Promise.resolve(json(answer));
    }),
  );
  return { state, posts, presence, respond };
}

function setup(snapshot?: (chatId: string) => Snapshot) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const runtime = chat.threads[chatId];
  runtime.thread.messages = [
    { role: "user", content: "Change the dataset", message_id: "m1" },
    { role: "assistant", content: "Restarted training", message_id: "m2" },
  ] as typeof runtime.thread.messages;
  runtime.thread.title = "Heavy2";
  runtime.history = { start: 0, revision: "rev-7" };
  const store = setUpStore({
    chat,
    config: { ...setUpStore().getState().config, host: "web", dev: true },
  });
  const server = installServer(
    chatId,
    snapshot ? snapshot(chatId) : baseSnapshot(chatId),
  );
  const quote = vi.fn(() => true);
  const branch = vi.fn();
  function Harness() {
    const ctx = useCollaborationContext();
    useRegisterBranch(branch);
    return (
      <div>
        <button
          type="button"
          disabled={!ctx?.snapshot}
          onClick={() => ctx?.openThread("m1")}
        >
          open m1
        </button>
        <CollaborationPanel />
      </div>
    );
  }
  const view = render(
    <CollaborationProvider chatId={chatId} enabled quote={quote} canQuote>
      <Harness />
    </CollaborationProvider>,
    { store },
  );
  return { ...view, chatId, server, quote, branch };
}

async function openThread(user: ReturnType<typeof setup>["user"]) {
  const open = await screen.findByRole("button", { name: "open m1" });
  await waitFor(() => expect(open).toBeEnabled());
  await user.click(open);
  return screen.findByRole("region", { name: "Thread" });
}

function threadWith(
  chatId: string,
  replies: Snapshot["threads"][number]["replies"],
  extra: Partial<Snapshot> = {},
): Snapshot {
  return baseSnapshot(chatId, {
    revision: 2,
    threads: [
      {
        id: "t1",
        message_id: "m1",
        anchor: null,
        replies,
        following: true,
        unread: 0,
      },
    ],
    ...extra,
  });
}

describe("thread pane", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("settles recreated history windows and publishes replacements and eviction", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    vi.stubGlobal("fetch", () => new Promise<Response>(() => undefined));
    const older = {
      role: "user" as const,
      message_id: "old",
      content: "First",
    };
    function Projection({ message }: { message?: typeof older }) {
      usePublishCommitted(["live"], new Map(message ? [["old", message]] : []));
      const ctx = useCollaborationContext();
      const loaded = ctx?.archived.get("old");
      return (
        <span>
          {ctx?.isCommitted("live") && "Live"}
          {typeof loaded?.content === "string" && loaded.content}
        </span>
      );
    }
    const view = (message?: typeof older) => (
      <CollaborationProvider
        chatId={chatId}
        enabled
        quote={() => true}
        canQuote
      >
        <Projection message={message} />
      </CollaborationProvider>
    );
    const { rerender } = render(view(), { store });
    expect(screen.getByText("Live")).toBeVisible();
    rerender(view(older));
    expect(screen.getByText("LiveFirst")).toBeVisible();
    rerender(view({ ...older, content: "Replaced" }));
    expect(screen.getByText("LiveReplaced")).toBeVisible();
    rerender(view());
    expect(screen.getByText("Live")).toBeVisible();
  });

  it("opens an archived message while the snapshot is pending and recovers after a failed read", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    const archived = {
      role: "user" as const,
      message_id: "older",
      content: "Check the earlier split",
    };
    let finish: (response: Response) => void = () => undefined;
    const first = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    const snapshot = baseSnapshot(chatId);
    const get = vi
      .fn<() => Promise<Response>>()
      .mockReturnValueOnce(first)
      .mockImplementation(() => Promise.resolve(json(snapshot)));
    vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) => {
      if (!String(input).endsWith(`/v1/chats/${chatId}/collaboration`))
        return new Promise<Response>(() => undefined);
      return init?.method === "POST" ? Promise.resolve(json(snapshot)) : get();
    });
    function Actions({ id }: { id: string }) {
      const actions = useMessageCollaboration(id);
      return actions ? (
        <button onClick={actions.openThread} type="button">
          Discuss {id}
        </button>
      ) : null;
    }
    const history = new Map([[archived.message_id, archived]]);
    function Archive() {
      usePublishCommitted([], history);
      return (
        <>
          <CommittedAnchor messageId="older" archived>
            <Actions id="older" />
          </CommittedAnchor>
          <CommittedAnchor messageId="stream">
            <Actions id="stream" />
          </CommittedAnchor>
          <CollaborationPanel />
        </>
      );
    }
    const { user } = render(
      <CollaborationProvider
        chatId={chatId}
        enabled
        quote={() => true}
        canQuote
      >
        <Archive />
      </CollaborationProvider>,
      { store },
    );
    expect(screen.queryByText("Discuss stream")).toBeNull();
    const open = screen.getByRole("button", { name: "Discuss older" });
    await user.click(open);
    expect(screen.getByText("Loading discussion…")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Close thread" }));
    expect(screen.queryByText("Loading discussion…")).toBeNull();
    await user.click(open);
    finish(json({ error: "Temporary failure" }, 503));
    await user.click(await screen.findByRole("button", { name: "Retry" }));
    const pane = await screen.findByRole("region", { name: "Thread" });
    expect(within(pane).getByText(archived.content)).toBeVisible();
    expect(screen.queryByText("Discuss stream")).toBeNull();
    expect(get).toHaveBeenCalledTimes(2);
  });

  it("offers the template reactions on a message and retains existing emoji", async () => {
    const pick = vi.fn();
    const { user } = render(
      <ReactionPicker mine={new Set(["✅"])} onPick={pick} />,
    );
    for (const emoji of [
      "👍",
      "❤️",
      "👀",
      "✅",
      "🎉",
      "🚀",
      "🤔",
      "👎",
      "⚠️",
      "😂",
      "🙏",
      "💡",
      "❓",
      "🧪",
      "🔍",
      "📌",
      "🛑",
      "😄",
      "❌",
    ]) {
      const choice = screen.getByRole("button", { name: emoji });
      expect(choice).toHaveAttribute("aria-pressed", String(emoji === "✅"));
    }
    await user.click(screen.getByRole("button", { name: "🧪" }));
    expect(pick).toHaveBeenCalledWith("🧪");
  });

  it("reacts to the original message from the thread without sending a reply", async () => {
    const { user, server } = setup((id) =>
      baseSnapshot(id, {
        reactions: [{ message_id: "m1", emoji: "👀", actor: ALICE }],
      }),
    );
    const pane = await openThread(user);
    expect(within(pane).getByRole("button", { name: "👀 1" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    await user.click(
      within(pane).getByRole("button", { name: "React to original message" }),
    );
    const picker = await screen.findByRole("group", { name: "Reactions" });
    await user.click(within(picker).getByRole("button", { name: "👀" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "react",
      message_id: "m1",
      emoji: "👀",
      add: false,
    });
  });

  it("posts a reply with request and history revision, then shows it", async () => {
    const { user, server, chatId } = setup();
    server.respond.next = (command) =>
      threadWith(chatId, [
        {
          id: "r1",
          author: ALICE,
          body: String(command.body),
          created_at_ms: 1,
          mentions: [],
        },
      ]);
    const pane = await openThread(user);
    expect(within(pane).getByText("Change the dataset")).toBeInTheDocument();
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "Which **checkpoint**?");
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));
    await within(pane).findByRole("article", { name: "Reply from Alice" });
    expect(server.posts).toHaveLength(1);
    expect(server.posts[0]).toMatchObject({
      type: "reply",
      message_id: "m1",
      body: "Which **checkpoint**?",
      mentions: [],
      history_revision: "rev-7",
    });
    expect(server.posts[0].request_id).toEqual(expect.any(String));
    expect(box).toHaveValue("");
    // Markdown renders through the shared renderer.
    expect(within(pane).getByText("checkpoint").tagName).toBe("STRONG");
  });

  it("keeps text typed immediately after choosing a mention in order", async () => {
    const { user, server } = setup();
    const pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "@fer");
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) =>
      frames.push(callback),
    );
    await user.click(within(pane).getByRole("option", { name: /fern-27/ }));
    await user.keyboard("W");
    expect(box).toHaveValue("@fern-27 W");
    act(() => frames.splice(0).forEach((frame) => frame(16)));
    await user.keyboard("hat changed?");
    expect(box).toHaveValue("@fern-27 What changed?");
    expect(server.posts).toHaveLength(0);
  });

  it("previews exactly what an existing agent receives before asking it", async () => {
    const { user, server } = setup();
    const pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "@fer");
    const listbox = within(pane).getByRole("listbox", { name: "Mention" });
    expect(
      within(listbox).getByRole("option", { name: /fern-27/ }),
    ).toBeInTheDocument();
    await user.keyboard("{Enter}");
    expect(box).toHaveValue("@fern-27 ");
    await user.type(box, "which checkpoint?");
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));

    const dialog = await screen.findByRole("dialog", {
      name: "Send request to fern-27",
    });
    expect(server.posts).toHaveLength(0);
    expect(within(dialog).getByText(/Heavy2/)).toBeInTheDocument();
    expect(within(dialog).getByText("m1")).toBeInTheDocument();
    expect(within(dialog).getByText(/visible to everyone/)).toBeInTheDocument();
    await user.click(
      within(dialog).getByRole("button", { name: "Send request" }),
    );
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "ask",
      message_id: "m1",
      agent_id: "agent-fern",
      body: "@fern-27 which checkpoint?",
      mentions: [],
      history_revision: "rev-7",
    });
    await waitFor(() => expect(box).toHaveValue(""));
  });

  it("asks several models in discussion mode with the default turn limit", async () => {
    const { user, server } = setup();
    const pane = await openThread(user);
    await user.type(
      within(pane).getByRole("combobox", { name: "Thread reply" }),
      "Compare both runs",
    );
    await user.click(within(pane).getByRole("button", { name: "Ask options" }));
    expect(within(pane).getByRole("checkbox", { name: "gpt-a" })).toBeChecked();
    await user.click(within(pane).getByRole("checkbox", { name: "gpt-b" }));
    await user.click(within(pane).getByRole("radio", { name: "Discussion" }));
    expect(
      within(pane).getByRole("spinbutton", { name: "Turn limit" }),
    ).toHaveValue(100);
    await user.click(within(pane).getByRole("button", { name: "Ask agent" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "ask",
      message_id: "m1",
      body: "Compare both runs",
      models: ["gpt-a", "gpt-b"],
      mode: "discussion",
      turn_cap: 100,
    });
    expect(server.posts[0]).not.toHaveProperty("agent_id");
  });

  it("shows run status on the question and routes approval controls", async () => {
    const question = {
      id: "q1",
      author: ALICE,
      body: "Which checkpoint are we evaluating?",
      created_at_ms: 1,
      mentions: [],
      ask: true,
      run_id: "run-1",
    };
    // A genuine multi-turn discussion: several models share a turn budget.
    const run = {
      id: "run-1",
      thread_id: "t1",
      question_id: "q1",
      requester_id: "alice",
      status: "waiting" as const,
      mode: "discussion",
      models: ["gpt-a", "gpt-b"],
      turns: 3,
      turn_cap: 100,
      detail: "inspecting eval.py",
      approval: {
        id: "ap-1",
        text: "Run shell: python eval.py",
        owner_id: "alice",
        can_take_over: false,
      },
    };
    const { user, server } = setup((chatId) =>
      threadWith(chatId, [question], { runs: [run] }),
    );
    const pane = await openThread(user);
    const article = within(pane).getByRole("article", {
      name: "Reply from Alice",
    });
    expect(within(article).getByLabelText("working")).toHaveTextContent("⏳");
    expect(within(article).getByRole("status")).toHaveTextContent(
      "Waiting for approval",
    );
    expect(
      within(article).getByText(/^gpt-a, gpt-b · Discussion · 3\/100 turns/),
    ).toBeInTheDocument();
    expect(within(article).getByText("inspecting eval.py")).toBeInTheDocument();
    const approval = within(article).getByRole("group", {
      name: "Approval required",
    });
    expect(
      within(approval).queryByRole("button", { name: "Take over" }),
    ).not.toBeInTheDocument();
    await user.click(within(approval).getByRole("button", { name: "Approve" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "approve",
      run_id: "run-1",
      approval_id: "ap-1",
    });
    await user.click(within(article).getByRole("button", { name: "Stop run" }));
    await waitFor(() => expect(server.posts).toHaveLength(2));
    expect(server.posts[1]).toMatchObject({
      type: "cancel_run",
      run_id: "run-1",
    });
  });

  it("offers takeover, not approval, to another eligible member", async () => {
    const { user, server } = setup((chatId) =>
      threadWith(
        chatId,
        [
          {
            id: "q1",
            author: BOB,
            body: "Run eval",
            created_at_ms: 1,
            mentions: [],
            ask: true,
          },
        ],
        {
          runs: [
            {
              id: "run-1",
              thread_id: "t1",
              question_id: "q1",
              requester_id: "bob",
              status: "waiting",
              mode: "independent",
              models: ["gpt-a"],
              turns: 1,
              turn_cap: 100,
              approval: {
                id: "ap-1",
                text: "Run shell",
                owner_id: "bob",
                can_take_over: true,
              },
            },
          ],
        },
      ),
    );
    const pane = await openThread(user);
    const approval = within(pane).getByRole("group", {
      name: "Approval required",
    });
    expect(within(approval).getByText(/Waiting for Bob/)).toBeInTheDocument();
    expect(
      within(approval).queryByRole("button", { name: "Approve" }),
    ).not.toBeInTheDocument();
    await user.click(
      within(approval).getByRole("button", { name: "Take over" }),
    );
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "takeover",
      run_id: "run-1",
      approval_id: "ap-1",
    });
  });

  it("quotes into the main draft without sending, reacts and follows", async () => {
    const reply = {
      id: "r1",
      author: BOB,
      body: "Use checkpoint 12",
      created_at_ms: 1,
      mentions: [],
    };
    const { user, server, quote } = setup((chatId) =>
      threadWith(chatId, [reply], {
        reactions: [{ message_id: "r1", emoji: "👍", actor: BOB }],
      }),
    );
    const pane = await openThread(user);
    const article = within(pane).getByRole("article", {
      name: "Reply from Bob",
    });
    await user.click(
      within(article).getByRole("button", { name: "Quote to draft" }),
    );
    expect(quote).toHaveBeenCalledWith(
      expect.stringContaining("Use checkpoint 12"),
    );
    expect(server.posts).toHaveLength(0);

    const chip = within(article).getByRole("button", { name: "👍 1" });
    expect(chip).toHaveAttribute("aria-pressed", "false");
    expect(chip).toHaveAttribute("title", expect.stringContaining("Bob"));
    await user.click(chip);
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "react",
      message_id: "r1",
      emoji: "👍",
      add: true,
    });

    await user.click(
      within(pane).getByRole("button", { name: "Unfollow thread" }),
    );
    await waitFor(() => expect(server.posts).toHaveLength(2));
    expect(server.posts[1]).toMatchObject({
      type: "follow",
      thread_id: "t1",
      following: false,
    });
  });

  it("keeps the draft and offers Branch when the anchor lock refuses", async () => {
    const { user, server, branch } = setup();
    server.respond.next = () =>
      json(
        {
          error:
            "Message m1 has a discussion thread, so it cannot be edited. Discussed messages are immutable; use Branch from here to continue from an earlier point in a new chat.",
        },
        409,
      );
    const pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "late reply");
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));
    const alert = await within(pane).findByRole("alert");
    expect(alert).toHaveTextContent("Branch from here");
    expect(box).toHaveValue("late reply");
    await user.click(
      within(alert).getByRole("button", { name: "Branch from here" }),
    );
    expect(branch).toHaveBeenCalledWith("m1");
  });

  it("closes on Escape and keeps a separate draft per thread", async () => {
    const { user } = setup();
    let pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "unsent thought");
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("region", { name: "Thread" })).toBeNull();
    pane = await openThread(user);
    expect(
      within(pane).getByRole("combobox", { name: "Thread reply" }),
    ).toHaveValue("unsent thought");
  });
});

const STRAY = "6f1c2a4e-9b7d-4c3e-8a21-5d0f9e7b3c10";

function askedRun(overrides: Partial<Run> & Pick<Run, "id">): Run {
  return {
    thread_id: "t1",
    question_id: `q-${overrides.id}`,
    requester_id: "alice",
    status: "completed",
    mode: "independent",
    models: ["gpt-a"],
    turns: 1,
    turn_cap: 100,
    ...overrides,
  };
}

/** One thread whose questions each started one run. */
function askedThread(
  chatId: string,
  asks: { body: string; run: Run; at?: number }[],
  extra: Partial<Snapshot> = {},
): Snapshot {
  return threadWith(
    chatId,
    asks.map(({ body, run, at }) => ({
      id: run.question_id,
      author: ALICE,
      body,
      created_at_ms: at ?? 1,
      mentions: [],
      ask: true,
      run_id: run.id,
    })),
    { runs: asks.map(({ run }) => run), ...extra },
  );
}

function questionArticle(pane: HTMLElement, body: string): HTMLElement {
  const article = within(pane).getByText(body).closest("article");
  if (!article) throw new Error(`No reply article holds "${body}"`);
  return article;
}

describe("thread actions and runs", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("keeps the reaction hint closed over its picker; Escape closes only the picker", async () => {
    const { user } = setup((chatId) =>
      threadWith(chatId, [
        {
          id: "r1",
          author: BOB,
          body: "Use checkpoint 12",
          created_at_ms: 1,
          mentions: [],
        },
      ]),
    );
    const pane = await openThread(user);
    const react = within(pane).getByRole("button", { name: "Add reaction" });
    await user.hover(react);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      "Add reaction",
    );
    await user.click(react);
    const picker = screen.getByRole("group", { name: "Reactions" });
    // A small pointer move over the trigger must not reopen the hint on top.
    await user.pointer([
      { target: react, coords: { x: 3, y: 3 } },
      { target: react, coords: { x: 5, y: 3 } },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 400));
    expect(screen.queryByRole("tooltip")).toBeNull();
    await user.keyboard("{Escape}");
    await waitFor(() => expect(picker).not.toBeInTheDocument());
    expect(screen.getByRole("region", { name: "Thread" })).toBe(pane);
    await waitFor(() => expect(react).toHaveFocus());
  });

  it("keeps reply and composer actions as compact icons with exact names", async () => {
    const { user } = setup((chatId) =>
      threadWith(chatId, [
        {
          id: "r1",
          author: BOB,
          body: "Use checkpoint 12",
          created_at_ms: 1,
          mentions: [],
        },
      ]),
    );
    const pane = await openThread(user);
    const article = within(pane).getByRole("article", {
      name: "Reply from Bob",
    });
    const actions = within(article).getByRole("group", {
      name: "Reply actions",
    });
    // Without reactions a reply has no row of buttons: they share its header.
    expect(article.querySelector("header")).toContainElement(actions);
    expect(article.querySelector("footer")).toBeNull();
    const icons = [
      ...["Add reaction", "Quote to draft", "Propose decision"].map((name) =>
        within(actions).getByRole("button", { name }),
      ),
      ...["Ask options", "Ask agent", "Send reply"].map((name) =>
        within(pane).getByRole("button", { name }),
      ),
    ];
    for (const icon of icons) {
      expect(icon).toHaveTextContent("");
      expect(icon.querySelector("svg")).not.toBeNull();
    }

    const send = within(pane).getByRole("button", { name: "Send reply" });
    const ask = within(pane).getByRole("button", { name: "Ask agent" });
    expect(send.className).toMatch(/variant-primary/);
    expect(ask.className).not.toMatch(/variant-primary/);
    expect(send).toBeDisabled();
    expect(ask).toBeDisabled();
    // A disabled icon keeps a native hint: tooltips need pointer events.
    expect(send).toHaveAttribute("title", "Send reply (Enter)");

    // Keyboard focus reaches the options toggle and shows its hint.
    await user.tab();
    const toggle = within(pane).getByRole("button", { name: "Ask options" });
    expect(toggle).toHaveFocus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent("Ask options");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).not.toHaveAttribute("aria-controls");
    await user.keyboard("{Enter}");
    const options = within(pane).getByRole("group", { name: "Ask options" });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toHaveAttribute("aria-controls", options.id);

    await user.type(
      within(pane).getByRole("combobox", { name: "Thread reply" }),
      "Ready",
    );
    expect(send).toBeEnabled();
    expect(send).not.toHaveAttribute("title");
  });

  it("names who answers and shows no turn budget unless several models discuss", async () => {
    const cases: [string, Partial<Run>, string][] = [
      ["Solo question", {}, "gpt-a"],
      ["Named question", { models: ["agent:agent-fern"] }, "@fern-27"],
      // Unknown, prefix-only and alias-less ids never show raw.
      ["Stray question", { models: [`agent:${STRAY}`] }, "existing agent"],
      ["Prefix question", { models: ["agent:agent-fer"] }, "existing agent"],
      ["Raw question", { models: ["agent:agent-raw"] }, "existing agent"],
      [
        "Pair question",
        { models: ["gpt-a", "gpt-b"], turns: 1, status: "failed" },
        "gpt-a, gpt-b · Independent · 1 of 2 answered",
      ],
    ];
    const { user } = setup((chatId) =>
      askedThread(
        chatId,
        cases.map(([body, run], index) => ({
          body,
          run: askedRun({ id: `run-${index}`, turns: 0, ...run }),
        })),
        {
          agents: [
            ...baseSnapshot(chatId).agents,
            {
              id: "agent-raw",
              name: "agent-raw",
              kind: "agent",
              status: "idle",
            },
          ],
        },
      ),
    );
    const pane = await openThread(user);
    for (const [body, , who] of cases)
      expect(
        within(questionArticle(pane, body)).getByText(who),
      ).toBeInTheDocument();
    expect(pane).not.toHaveTextContent(/\/\s*100|turns|agent:|agent-raw/);
    expect(pane).not.toHaveTextContent(STRAY);
  });

  it("times an active run from its question and shows only its own live tool", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    const now = Date.UTC(2026, 0, 2, 9, 30, 0);
    vi.setSystemTime(now);
    const slot = (id: string, summary: string): Agent => ({
      id,
      name: `${id} seat`,
      kind: "agent",
      status: "running",
      summary,
    });
    const active = askedRun({ id: "run-1", status: "running", turns: 0 });
    const ask = { body: "Profile the eval", at: now - 125_000, run: active };
    const { user, server, chatId } = setup((id) =>
      askedThread(id, [ask], {
        agents: [
          slot("collab:run-1:p0", "thread fork · shell"),
          // Another run, a longer id, free text, arguments, a non-slot agent.
          slot("collab:run-10:p0", "thread fork · rm"),
          slot("collab:run-1:p0x", "thread fork · tree"),
          slot("collab:run-1:p1", "reading secrets.txt"),
          slot("collab:run-1:p2", "thread fork · cat /etc/passwd"),
          slot("agent-grep", "thread fork · grep"),
        ],
      }),
    );
    let pane = await openThread(user);
    let article = questionArticle(pane, "Profile the eval");
    const status = within(article).getByRole("status");
    expect(status).toHaveTextContent("Working");
    // The live region never ticks: the clock sits outside it.
    expect(status.textContent).not.toMatch(/\d/);
    const elapsed = within(article).getByText("2m 05s");
    expect(elapsed.closest('[role="status"], [aria-live]')).toBeNull();
    expect(within(article).getByText("shell").tagName).toBe("CODE");
    for (const hidden of ["rm", "tree", "secrets", "passwd", "grep"])
      expect(article).not.toHaveTextContent(hidden);
    expect(article).not.toHaveTextContent(/\/\s*100|turns/);

    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(within(article).getByText("3m 05s")).toBeInTheDocument();

    // Only the clock has its own timer; closing the pane clears it.
    const timers = vi.getTimerCount();
    await user.click(
      within(pane).getByRole("button", { name: "Close thread" }),
    );
    expect(screen.queryByRole("region", { name: "Thread" })).toBeNull();
    expect(vi.getTimerCount()).toBe(timers - 1);

    // Reopened later, it still counts from the question.
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    pane = await openThread(user);
    article = questionArticle(pane, "Profile the eval");
    expect(within(article).getByText("3m 15s")).toBeInTheDocument();

    // A run that ends stops timing and drops the tool.
    server.respond.next = (command) =>
      command.type === "cancel_run"
        ? askedThread(chatId, [
            { ...ask, run: { ...active, status: "cancelled" } },
          ])
        : server.state.snapshot;
    await user.click(within(article).getByRole("button", { name: "Stop run" }));
    await waitFor(() =>
      expect(within(article).getByRole("status")).toHaveTextContent("Stopped"),
    );
    expect(within(article).queryByText(/^\d+m \d+s$/)).toBeNull();
    expect(article).not.toHaveTextContent("shell");
    expect(within(article).getByText("gpt-a")).toBeInTheDocument();
  });
});

describe("presence", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("beats presence for the open thread and reports typing", async () => {
    const { user, server } = setup();
    await waitFor(() =>
      expect(server.presence).toContainEqual(
        expect.objectContaining({ type: "presence", typing: false }),
      ),
    );
    const pane = await openThread(user);
    await user.type(
      within(pane).getByRole("combobox", { name: "Thread reply" }),
      "hi",
    );
    await waitFor(() =>
      expect(server.presence).toContainEqual(
        expect.objectContaining({ typing: true, message_id: "m1" }),
      ),
    );
    // Keystrokes are throttled to one typing beat, never streamed.
    expect(
      server.presence.filter((entry) => entry.typing === true),
    ).toHaveLength(1);
    expect(JSON.stringify(server.presence)).not.toContain("hi");
  });
});

describe("collaboration projections", () => {
  it("counts typed mentions only outside code and quotes", () => {
    const fern = { id: "agent-fern", name: "fern-27", kind: "agent" as const };
    expect(liveMentions("ask @fern-27 now", [fern])).toEqual([fern]);
    expect(liveMentions("run `@fern-27` here", [fern])).toEqual([]);
    expect(liveMentions("```\n@fern-27\n```", [fern])).toEqual([]);
    expect(liveMentions("> @fern-27 said so", [fern])).toEqual([]);
    expect(liveMentions("email@fern-27", [fern])).toEqual([]);
    expect(maskInertText("a `b` c")).toBe("a     c");
    const snapshot = baseSnapshot("c1");
    expect(
      referencedParticipants("cc @Bob and `@fern-27`", snapshot).map(
        (entry) => entry.id,
      ),
    ).toEqual(["bob"]);
    // The viewer is never offered as a mention.
    expect(referencedParticipants("@Alice", snapshot)).toEqual([]);
  });

  it("formats elapsed run time compactly", () => {
    expect(
      [-5, 59_999, 125_000, 3_725_000, 90_061_000].map(formatElapsed),
    ).toEqual(["0s", "59s", "2m 05s", "1h 02m", "1d 01h"]);
  });

  it("locks anchors and earlier rewinds but not later rows", () => {
    const guard = createRewindGuard(
      ["m1", "m2", "m3", "m4"],
      new Set(["m2"]),
      2,
    );
    expect(guard.anchored("m2")).toBe(true);
    expect(guard.rewindBlocked("m1")).toBe(true);
    expect(guard.rewindBlocked("m2")).toBe(true);
    expect(guard.rewindBlocked("m3")).toBe(false);
    expect(guard.rewindBlocked("m4")).toBe(false);
    expect(guard.retryBlocked).toBe(false);
    // Rows outside the loaded window are older: any anchor may follow them.
    expect(guard.rewindBlocked("archived")).toBe(true);
    const tail = createRewindGuard(["m1", "m2", "m3"], new Set(["m3"]), 1);
    expect(tail.retryBlocked).toBe(true);
    const none = createRewindGuard(["m1"], new Set(), 0);
    expect(none.rewindBlocked("archived")).toBe(false);
  });

  it("matches all anchor fields and dedupes reactions per actor", () => {
    const anchor = {
      kind: "code",
      resource: "eval.py",
      revision: "r1",
      selection: "lines=3-5",
    };
    expect(sameAnchor(anchor, { ...anchor })).toBe(true);
    expect(sameAnchor(anchor, { ...anchor, revision: "r2" })).toBe(false);
    expect(sameAnchor(null, undefined)).toBe(true);
    const snapshot = baseSnapshot("c1", {
      threads: [
        {
          id: "plain",
          message_id: "m1",
          replies: [],
          following: false,
          unread: 0,
        },
        {
          id: "code",
          message_id: "m1",
          anchor,
          replies: [],
          following: false,
          unread: 0,
        },
      ],
      reactions: [
        { message_id: "m1", emoji: "👍", actor: ALICE },
        { message_id: "m1", emoji: "👍", actor: ALICE },
        { message_id: "m1", emoji: "👍", actor: BOB },
        { message_id: "m2", emoji: "🎉", actor: BOB },
      ],
    });
    expect(findThread(snapshot, "m1")?.id).toBe("plain");
    expect(findThread(snapshot, "m1", anchor)?.id).toBe("code");
    expect(
      findThread(snapshot, "m1", { ...anchor, selection: "lines=9" }),
    ).toBeUndefined();
    expect(reactionGroups(snapshot.reactions, "m1", "alice")).toEqual([
      { emoji: "👍", count: 2, mine: true, actors: [ALICE, BOB] },
    ]);
  });
});

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => state,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

describe("thread pane review fixes", () => {
  afterEach(() => {
    cleanup();
    setVisibility("visible");
    setEventBusAccount(null);
    vi.unstubAllGlobals();
  });

  it("marks seen through the last rendered reply only while visible", async () => {
    setVisibility("hidden");
    const replies = [
      { id: "r1", author: BOB, body: "one", created_at_ms: 1, mentions: [] },
      { id: "r2", author: BOB, body: "two", created_at_ms: 2, mentions: [] },
    ];
    const { user, server } = setup((chatId) => {
      const snapshot = threadWith(chatId, replies);
      snapshot.threads[0].unread = 2;
      return snapshot;
    });
    const pane = await openThread(user);
    expect(within(pane).getAllByRole("article")).toHaveLength(2);
    const seen = () => server.posts.filter((post) => post.type === "seen");
    expect(seen()).toHaveLength(0);

    act(() => setVisibility("visible"));
    await waitFor(() => expect(seen()).toHaveLength(1));
    expect(seen()[0]).toMatchObject({
      type: "seen",
      thread_id: "t1",
      through_reply_id: "r2",
    });
    expect(seen()[0]).not.toHaveProperty("all");

    await user.click(
      within(pane).getByRole("button", { name: "Mark thread read" }),
    );
    await waitFor(() => expect(seen()).toHaveLength(2));
    expect(seen()[1]).toMatchObject({
      type: "seen",
      thread_id: "t1",
      all: true,
    });
    expect(seen()[1]).not.toHaveProperty("through_reply_id");
  });

  it("keeps the re-review guard when the anchor changes while closed", async () => {
    const { user, server, store, chatId } = setup();
    let pane = await openThread(user);
    await user.type(
      within(pane).getByRole("combobox", { name: "Thread reply" }),
      "draft reply",
    );
    await user.keyboard("{Escape}");
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: chatId,
          seq: "1",
          type: "message_updated",
          message_id: "m1",
          message: {
            role: "user",
            content: "Change the dataset to v2",
            message_id: "m1",
          },
        }),
      );
    });
    pane = await openThread(user);
    await within(pane).findByText("Change the dataset to v2");
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));
    expect(await within(pane).findByRole("alert")).toHaveTextContent(
      /changed after you started/,
    );
    expect(server.posts).toHaveLength(0);
    await user.click(
      within(pane).getByRole("button", { name: "I reviewed it" }),
    );
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "reply",
      body: "draft reply",
    });
  });

  it("drops a pending agent preview when the account changes", async () => {
    const { user, server } = setup();
    const pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "@fer");
    await user.keyboard("{Enter}");
    await user.type(box, "which checkpoint?");
    await user.click(within(pane).getByRole("button", { name: "Send reply" }));
    await screen.findByRole("dialog", { name: "Send request to fern-27" });
    act(() => setEventBusAccount({ id: "mallory", role: "user" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(server.posts.filter((post) => post.type === "ask")).toHaveLength(0);
  });

  it("renders validated artifact chips inside replies", async () => {
    const { user } = setup((chatId) =>
      threadWith(chatId, [
        {
          id: "r1",
          author: BOB,
          body: `See [report](refact://artifact/${chatId}/report.md).`,
          created_at_ms: 1,
          mentions: [],
        },
      ]),
    );
    const pane = await openThread(user);
    const article = within(pane).getByRole("article", {
      name: "Reply from Bob",
    });
    expect(within(article).getByTestId("artifact-chip")).toHaveTextContent(
      "report",
    );
  });
});

function approvalThread(chatId: string, text: string, ownerId = "alice") {
  return threadWith(
    chatId,
    [
      {
        id: "q1",
        author: ALICE,
        body: "Run the eval",
        created_at_ms: 1,
        mentions: [],
        ask: true,
        run_id: "run-1",
      },
    ],
    {
      runs: [
        {
          id: "run-1",
          thread_id: "t1",
          question_id: "q1",
          requester_id: "alice",
          status: "waiting",
          mode: "independent",
          models: ["gpt-a"],
          turns: 1,
          turn_cap: 100,
          approval: {
            id: "ap-1",
            text,
            owner_id: ownerId,
            can_take_over: false,
          },
        },
      ],
    },
  );
}

function engineApproval(args: string, reason: string) {
  return `fern-27 wants to run \`shell\`:\n\`\`\`json\n${args}\n\`\`\`\nReason: ${reason}`;
}

describe("approval requests", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("shows the literal command, the exact other arguments and the reason as plain text", async () => {
    const command =
      "echo `date` && cat **notes**.md\n[docs](javascript:alert(1)) \u202eexe.txt\u061c";
    const args = JSON.stringify(
      { command, timeout: 600, workdir: "/srv/<app>" },
      null,
      2,
    );
    const { user, server } = setup((chatId) =>
      approvalThread(chatId, engineApproval(args, "shell needs **approval**")),
    );
    const pane = await openThread(user);
    const approval = within(pane).getByRole("group", {
      name: "Approval required",
    });
    expect(
      within(approval).getByRole("region", { name: "Command" }).textContent,
    ).toBe(
      command.replace("\u202e", "\\u{202e}").replace("\u061c", "\\u{61c}"),
    );
    expect(
      within(approval).getByRole("region", { name: "Tool arguments" })
        .textContent,
    ).toBe('"timeout": 600\n"workdir": "/srv/<app>"');
    expect(within(approval).getByText("shell").tagName).toBe("CODE");
    expect(
      within(approval).getByText("Reason: shell needs **approval**"),
    ).toBeInTheDocument();
    // Shared text is never rendered as Markdown or links.
    expect(approval.querySelector("a, strong, em, script")).toBeNull();
    await user.click(within(approval).getByRole("button", { name: "Deny" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "deny",
      run_id: "run-1",
      approval_id: "ap-1",
    });
  });

  it("keeps the engine's arguments verbatim when a readable view would not be exact", async () => {
    const args = '{\n  "command": "run",\n  "retries": 1.0\n}';
    const { user } = setup((chatId) =>
      approvalThread(chatId, engineApproval(args, "rule"), "bob"),
    );
    const pane = await openThread(user);
    const approval = within(pane).getByRole("group", {
      name: "Approval required",
    });
    expect(
      within(approval).queryByRole("region", { name: "Command" }),
    ).toBeNull();
    expect(
      within(approval).getByRole("region", { name: "Tool arguments" })
        .textContent,
    ).toBe(args);
    expect(within(approval).getByText(/Waiting for Bob/)).toBeInTheDocument();
  });

  it("shows an unrecognised request whole", async () => {
    const text = "Run `deploy` with\n```\nunclosed fence";
    const { user } = setup((chatId) => approvalThread(chatId, text));
    const pane = await openThread(user);
    const approval = within(pane).getByRole("group", {
      name: "Approval required",
    });
    expect(
      within(approval).getByRole("region", { name: "Approval request" })
        .textContent,
    ).toBe(text);
    expect(
      within(approval).getByRole("button", { name: "Approve" }),
    ).toBeEnabled();
  });
});

describe("ask options", () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("keeps choices and the draft while the options close and reopen", async () => {
    const { user, server } = setup();
    const pane = await openThread(user);
    const box = within(pane).getByRole("combobox", { name: "Thread reply" });
    await user.type(box, "Compare both runs");
    const toggle = within(pane).getByRole("button", { name: "Ask options" });
    await user.click(toggle);
    const options = within(pane).getByRole("group", { name: "Ask options" });
    expect(toggle).toHaveAttribute("aria-controls", options.id);
    await user.click(within(options).getByRole("checkbox", { name: "gpt-b" }));
    await user.click(within(options).getByRole("radio", { name: "Consensus" }));
    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(
      within(pane).queryByRole("group", { name: "Ask options" }),
    ).toBeNull();
    await user.click(toggle);
    expect(within(pane).getByRole("checkbox", { name: "gpt-b" })).toBeChecked();
    expect(
      within(pane).getByRole("radio", { name: "Consensus" }),
    ).toBeChecked();
    expect(box).toHaveValue("Compare both runs");
    await user.click(within(pane).getByRole("button", { name: "Ask agent" }));
    await waitFor(() => expect(server.posts).toHaveLength(1));
    expect(server.posts[0]).toMatchObject({
      type: "ask",
      models: ["gpt-a", "gpt-b"],
      mode: "consensus",
    });
  });
});

describe("collaboration panel layout", () => {
  const css = (path: string) =>
    readFileSync(join(process.cwd(), "src", path), "utf8");
  const rule = (source: string, selector: string) => {
    const start = source.indexOf(`\n${selector} {`);
    expect(start).toBeGreaterThanOrEqual(0);
    return source.slice(start, source.indexOf("}", start));
  };

  it("keeps Thread and Team header controls clear of workspace pane controls", () => {
    // The workspace reserves this inset for its floating chat pane controls.
    expect(
      rule(
        css("features/Workspace/GroupSplitView.module.css"),
        ".chatPane:has(> [data-chat-pin])",
      ),
    ).toContain("--chat-pane-actions-width:");
    for (const path of [
      "features/Collaboration/ThreadPane.module.css",
      "features/Collaboration/Team.module.css",
    ]) {
      const header = rule(css(path), ".header");
      expect(header).toMatch(
        /padding-inline:[^;]*var\(--chat-pane-actions-width,[^;]*\);/,
      );
      // No shorthand afterwards may override the reserved inline end.
      expect(header).not.toMatch(/\n\s*padding:/);
    }
  });

  it("covers the transcript with an opaque take-over and sizes thread rows to the pane", () => {
    const takeover = rule(
      css("features/Collaboration/Collaboration.module.css"),
      ".takeover",
    );
    // The translucent overlay tone sits on the solid app background.
    expect(takeover).toContain("background-color: var(--rf-bg);");
    expect(takeover).not.toMatch(/\n\s*background:/);
    const thread = css("features/Collaboration/ThreadPane.module.css");
    expect(rule(thread, ".pane")).toContain("container: thread-pane / size;");
    expect(rule(thread, ".replies")).toContain(
      "min-height: var(--thread-replies-min);",
    );
    const approval = rule(thread, ".approval");
    expect(approval).toContain("max-height: 100cqb;");
    expect(approval).not.toContain("warning-soft");
    const options = rule(thread, ".askOptions");
    expect(options).toContain("flex: 0 1 auto;");
    expect(options).toContain("overflow-y: auto;");
    expect(thread).toMatch(
      /\.mentionOption\[aria-selected="true"\] \.mentionKind \{\s*color: var\(--rf-color-fg\);/,
    );
    // Narrow panes wrap the reply time and actions below the author.
    expect(rule(thread, ".replyMeta")).toContain("flex: none;");
    expect(thread).toMatch(
      /@container thread-pane \(max-width: [\d.]+rem\) \{\s*\.replyHeader \{\s*flex-wrap: wrap;/,
    );
  });
});
