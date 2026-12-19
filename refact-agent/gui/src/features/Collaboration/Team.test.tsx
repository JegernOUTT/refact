import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { sendChatCommand } from "../../services/refact/chatCommands";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { Team, type TeamProps } from "./Team";
import type {
  Actor,
  Agent,
  Assignment,
  Decision,
  Question,
  Run,
  Snapshot,
} from "./types";

// Setup files already imported the store graph; start from fresh modules so
// the mocks below reach Team and the chat command transport.
vi.hoisted(() => vi.resetModules());

vi.mock("./Inbox", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    Inbox: ({ view }: { view: string }) =>
      React.createElement("div", { "data-testid": "inbox-surface" }, view),
  };
});

vi.mock("./Anchors", async () => {
  const React = await vi.importActual<typeof import("react")>("react");
  return {
    Anchors: ({ messageId }: { messageId: string }) =>
      React.createElement(
        "div",
        { "data-testid": "anchors-surface" },
        messageId,
      ),
  };
});

vi.mock("../../services/refact/chatCommands", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("../../services/refact/chatCommands")>();
  return {
    ...actual,
    sendChatCommand: vi.fn(() => Promise.resolve(undefined)),
  };
});

const ALICE: Actor = { id: "acc-alice", name: "Alice", kind: "user" };
const BOB: Actor = { id: "acc-bob", name: "Bob", kind: "user" };
const CAROL: Actor = { id: "acc-carol", name: "Carol", kind: "user" };
const FERN: Agent = {
  id: "agent-fern",
  name: "fern-27",
  kind: "agent",
  status: "running",
  summary: "inspecting eval.py",
  files: ["eval.py"],
};
const T0 = 1_700_000_000_000;

const CONFIG = {
  apiKey: "test",
  lspPort: 8001,
  themeProps: {},
  host: "web" as const,
  engineServed: true,
};

function makeSnapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    chat_id: "chat-1",
    revision: 3,
    me: ALICE,
    members: [ALICE, BOB, CAROL],
    agents: [FERN],
    threads: [
      {
        id: "t-1",
        message_id: "msg-1",
        replies: [
          {
            id: "r-1",
            author: BOB,
            body: "Use checkpoint 27",
            created_at_ms: T0,
            mentions: [],
          },
          {
            id: "r-2",
            author: CAROL,
            body: "Agreed, 27 scores best",
            created_at_ms: T0 + 1,
            mentions: [],
          },
        ],
        following: true,
        unread: 0,
      },
      {
        id: "t-2",
        message_id: "msg-2",
        replies: [
          {
            id: "r-3",
            author: BOB,
            body: "Evaluate on the holdout split",
            created_at_ms: T0 + 2,
            mentions: [],
          },
        ],
        following: false,
        unread: 1,
      },
    ],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...overrides,
  };
}

function decision(overrides: Partial<Decision>): Decision {
  return {
    id: "d-1",
    message_id: "msg-1",
    body: "Evaluate checkpoint 27",
    author: BOB,
    sources: ["r-1", "msg-1"],
    scope: "chat",
    status: "proposed",
    created_at_ms: T0,
    ...overrides,
  };
}

function question(overrides: Partial<Question>): Question {
  return {
    id: "q-1",
    message_id: "msg-1",
    body: "Which split do we report?",
    author: BOB,
    options: ["Holdout", "Validation"],
    policy: "majority",
    voters: [ALICE.id, BOB.id],
    votes: {},
    status: "open",
    created_at_ms: T0,
    ...overrides,
  };
}

function chatState(goalContent?: string) {
  const base = createDefaultChatState();
  const runtime = base.threads[base.current_thread_id];
  const thread = {
    ...runtime.thread,
    id: "chat-1",
    tool_use: "agent" as const,
    ...(goalContent === undefined
      ? {}
      : {
          goal: {
            content: goalContent,
            version: 1,
            active: true,
            status: "active" as const,
            budget: {},
            progress: {},
            attempts: [],
            events: [],
          },
        }),
  };
  return {
    ...base,
    current_thread_id: "chat-1",
    open_thread_ids: ["chat-1"],
    threads: { "chat-1": { ...runtime, thread } },
  };
}

type Setup = Partial<TeamProps> & { goal?: string };

function setup(props: Setup = {}) {
  const send = vi.fn<TeamProps["send"]>(() => Promise.resolve());
  const openThread = vi.fn<TeamProps["openThread"]>();
  const quote = vi.fn<TeamProps["quote"]>();
  const close = vi.fn<TeamProps["close"]>();
  const { goal, ...rest } = props;
  const element = (overrides: Partial<TeamProps> = {}) => (
    <Team
      snapshot={makeSnapshot()}
      send={send}
      openThread={openThread}
      quote={quote}
      messageId="msg-1"
      close={close}
      view="home"
      {...rest}
      {...overrides}
    />
  );
  const view = render(element(), {
    preloadedState: {
      config: CONFIG,
      chat: chatState(goal) as never,
    },
  });
  return {
    ...view,
    send,
    openThread,
    quote,
    close,
    rerenderWith: (overrides: Partial<TeamProps>) =>
      view.rerender(element(overrides)),
  };
}

function card(name: string | RegExp) {
  return screen.getByRole("article", { name });
}

afterEach(() => {
  vi.mocked(sendChatCommand).mockClear();
});

describe("Team navigation", () => {
  it("offers every collaboration workflow and wires each to a real surface", async () => {
    const { user, openThread } = setup();
    expect(screen.getByRole("region", { name: "Team" })).toBeInTheDocument();
    const nav = screen.getByRole("navigation", { name: "Team workflows" });
    expect(
      within(nav)
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual([
      "Overview",
      "Decisions",
      "Questions",
      "Work",
      "Artifacts",
      "Presence",
      "Inbox",
      "Catch up",
      "Experts",
    ]);
    const workflows = screen.getByRole("list", {
      name: "Collaboration workflows",
    });
    expect(within(workflows).getAllByRole("button")).toHaveLength(12);

    await user.click(
      within(workflows).getByRole("button", { name: "Ask agents" }),
    );
    expect(openThread).toHaveBeenCalledWith("msg-1", undefined);

    await user.click(
      within(workflows).getByRole("button", { name: "Delegation" }),
    );
    expect(
      screen.getByRole("heading", { level: 2, name: "Assign or delegate" }),
    ).toHaveFocus();
    await user.click(
      screen.getByRole("button", { name: "Back to Work and handshakes" }),
    );
    expect(
      screen.getByRole("heading", { level: 2, name: "Work and handshakes" }),
    ).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: "Work" })).toHaveAttribute(
      "aria-current",
      "page",
    );

    await user.click(within(nav).getByRole("button", { name: "Inbox" }));
    expect(screen.getByTestId("inbox-surface")).toHaveTextContent("inbox");
    await user.click(within(nav).getByRole("button", { name: "Catch up" }));
    expect(screen.getByTestId("inbox-surface")).toHaveTextContent("recap");
    await user.click(within(nav).getByRole("button", { name: "Presence" }));
    expect(screen.getByTestId("inbox-surface")).toHaveTextContent("presence");
    await user.click(within(nav).getByRole("button", { name: "Experts" }));
    expect(screen.getByTestId("inbox-surface")).toHaveTextContent("experts");
    await user.click(within(nav).getByRole("button", { name: "Artifacts" }));
    expect(screen.getByTestId("anchors-surface")).toHaveTextContent("msg-1");
  });

  it("goes back one level on Escape and closes from the header", async () => {
    const { user, close } = setup({ view: "propose" });
    await user.click(screen.getByRole("textbox", { name: "Decision" }));
    await user.keyboard("{Escape}");
    expect(
      screen.getByRole("heading", { level: 2, name: "Decisions" }),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Close team panel" }));
    expect(close).toHaveBeenCalled();
  });

  it("disables discussion workflows until a message is selected", () => {
    setup({ messageId: "" });
    const workflows = screen.getByRole("list", {
      name: "Collaboration workflows",
    });
    expect(
      within(workflows).getByRole("button", { name: "Reactions" }),
    ).toBeDisabled();
    expect(
      within(workflows).getByRole("button", { name: "Decisions" }),
    ).toBeEnabled();
  });
});

describe("Team decisions", () => {
  it("proposes a decision citing replies and messages from several discussions", async () => {
    const { user, send } = setup({ view: "propose", sources: ["r-1"] });
    const form = screen.getByRole("form", { name: "Propose decision" });
    const sources = within(form).getByRole("group", { name: "Sources" });
    expect(
      within(sources).getByRole("checkbox", { name: "Bob: Use checkpoint 27" }),
    ).toBeChecked();
    await user.click(
      within(sources).getByRole("checkbox", {
        name: "Bob: Evaluate on the holdout split",
      }),
    );
    await user.click(
      within(sources).getByRole("checkbox", { name: "Main message msg-1" }),
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Decision" }),
      "Report checkpoint 27 on the holdout split",
    );
    await user.click(
      within(within(form).getByRole("radiogroup", { name: "Scope" })).getByRole(
        "radio",
        { name: "Project" },
      ),
    );
    await user.click(
      within(form).getByRole("button", { name: "Propose decision" }),
    );

    expect(send).toHaveBeenCalledWith({
      type: "propose",
      message_id: "msg-1",
      body: "Report checkpoint 27 on the holdout split",
      sources: ["r-1", "r-3", "msg-1"],
      scope: "project",
    });
    expect(
      await screen.findByRole("heading", { level: 2, name: "Decisions" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Decision proposed.");
  });

  it("requires a body and at least one source before proposing", async () => {
    const { user, send } = setup({ view: "propose" });
    const form = screen.getByRole("form", { name: "Propose decision" });
    const submit = within(form).getByRole("button", {
      name: "Propose decision",
    });
    expect(submit).toBeDisabled();
    await user.type(
      within(form).getByRole("textbox", { name: "Decision" }),
      "Ship it",
    );
    expect(submit).toBeEnabled();
    await user.click(
      within(form).getByRole("checkbox", { name: "Main message msg-1" }),
    );
    expect(submit).toBeDisabled();
    expect(
      within(form).getByText(
        "Choose at least one source message, reply or decision.",
      ),
    ).toBeInTheDocument();
    expect(send).not.toHaveBeenCalled();
  });

  it("surfaces a rejected proposal without leaving the form", async () => {
    const { user, send } = setup({ view: "propose" });
    send.mockRejectedValueOnce(new Error("scope widening is not allowed"));
    const form = screen.getByRole("form", { name: "Propose decision" });
    await user.type(
      within(form).getByRole("textbox", { name: "Decision" }),
      "Widen it",
    );
    await user.click(
      within(form).getByRole("button", { name: "Propose decision" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "scope widening is not allowed",
    );
    expect(within(form).getByRole("textbox", { name: "Decision" })).toHaveValue(
      "Widen it",
    );
  });

  it("accepts or rejects proposals and supersedes accepted decisions", async () => {
    const proposed = decision({ id: "d-1", body: "Evaluate checkpoint 27" });
    const accepted = decision({
      id: "d-2",
      body: "Use the holdout split",
      status: "accepted",
      sources: ["r-3"],
      message_id: "msg-2",
    });
    const { user, send, quote } = setup({
      view: "decisions",
      snapshot: makeSnapshot({ decisions: [proposed, accepted] }),
    });
    const list = screen.getByRole("list", { name: "Decisions" });
    expect(within(list).getAllByRole("article")).toHaveLength(2);

    const first = card("Decision: Evaluate checkpoint 27");
    expect(within(first).getByText("Proposed")).toBeInTheDocument();
    expect(
      within(first).getByRole("button", {
        name: "Open Bob: Use checkpoint 27",
      }),
    ).toBeInTheDocument();
    await user.click(within(first).getByRole("button", { name: "Accept" }));
    expect(send).toHaveBeenLastCalledWith({
      type: "resolve",
      decision_id: "d-1",
      status: "accepted",
    });
    await user.click(within(first).getByRole("button", { name: "Reject" }));
    expect(send).toHaveBeenLastCalledWith({
      type: "resolve",
      decision_id: "d-1",
      status: "rejected",
    });
    expect(
      within(first).queryByRole("button", { name: "Create task" }),
    ).not.toBeInTheDocument();

    const second = card("Decision: Use the holdout split");
    await user.click(
      within(second).getByRole("button", { name: "Quote to draft" }),
    );
    expect(quote).toHaveBeenCalledWith(
      expect.stringContaining("> Use the holdout split"),
    );
    await user.click(within(second).getByRole("button", { name: "Supersede" }));
    const form = screen.getByRole("form", { name: "Propose decision" });
    expect(
      within(form).getByRole("combobox", { name: "Supersedes" }),
    ).toHaveValue("d-2");
    expect(
      within(form).getByRole("checkbox", {
        name: "Decision: Use the holdout split",
      }),
    ).toBeChecked();
    await user.type(
      within(form).getByRole("textbox", { name: "Decision" }),
      "Use the test split instead",
    );
    await user.click(
      within(form).getByRole("button", { name: "Propose decision" }),
    );
    expect(send).toHaveBeenLastCalledWith({
      type: "propose",
      message_id: "msg-1",
      body: "Use the test split instead",
      sources: ["r-3", "d-2"],
      scope: "chat",
      supersedes: "d-2",
    });
  });

  it("filters decisions by status", async () => {
    const { user } = setup({
      view: "decisions",
      snapshot: makeSnapshot({
        decisions: [
          decision({ id: "d-1", body: "One" }),
          decision({ id: "d-2", body: "Two", status: "rejected" }),
        ],
      }),
    });
    const filters = screen.getByRole("group", {
      name: "Filter decisions by status",
    });
    await user.click(within(filters).getByRole("button", { name: "Rejected" }));
    expect(
      within(filters).getByRole("button", { name: "Rejected" }),
    ).toHaveAttribute("aria-pressed", "true");
    const list = screen.getByRole("list", { name: "Decisions" });
    expect(within(list).getAllByRole("article")).toHaveLength(1);
    expect(card("Decision: Two")).toBeInTheDocument();
  });

  it("saves an accepted decision to knowledge only after explicit confirmation", async () => {
    const { user, send } = setup({
      view: "decisions",
      snapshot: makeSnapshot({
        decisions: [decision({ id: "d-2", status: "accepted" })],
      }),
    });
    const accepted = card("Decision: Evaluate checkpoint 27");
    await user.click(
      within(accepted).getByRole("button", { name: "Save to knowledge" }),
    );
    expect(send).not.toHaveBeenCalled();
    const confirm = within(accepted).getByRole("group", {
      name: "Confirm save to knowledge",
    });
    expect(confirm).toHaveTextContent("people without access to this chat");
    await user.click(
      within(confirm).getByRole("button", {
        name: "Confirm save to knowledge",
      }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "save_knowledge",
      decision_id: "d-2",
    });
    expect(await within(accepted).findByRole("status")).toHaveTextContent(
      "Saved to project knowledge.",
    );
  });

  it("hides knowledge saving from members without knowledge rights", () => {
    const send = vi.fn<TeamProps["send"]>(() => Promise.resolve());
    render(
      provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: ALICE.id, username: "alice", role: "user" },
          },
        },
        <Team
          snapshot={makeSnapshot({
            decisions: [decision({ id: "d-2", status: "accepted" })],
          })}
          send={send}
          openThread={vi.fn()}
          quote={vi.fn()}
          messageId="msg-1"
          close={vi.fn()}
          view="decisions"
        />,
      ),
      { preloadedState: { config: CONFIG } },
    );
    const accepted = card("Decision: Evaluate checkpoint 27");
    expect(
      within(accepted).getByRole("button", { name: "Create task" }),
    ).toBeInTheDocument();
    expect(
      within(accepted).queryByRole("button", { name: "Save to knowledge" }),
    ).not.toBeInTheDocument();
  });

  it("creates a task with a pinned brief that keeps the decision sources", async () => {
    let taskBody: unknown;
    let documentBody: unknown;
    server.use(
      http.post("*/v1/tasks", async ({ request }) => {
        taskBody = await request.json();
        return HttpResponse.json({
          id: "task-9",
          name: "Decision: Evaluate checkpoint 27",
          status: "planning",
          created_at: "2024-01-01T00:00:00Z",
          updated_at: "2024-01-01T00:00:00Z",
          cards_total: 0,
          cards_done: 0,
          cards_failed: 0,
          agents_active: 0,
        });
      }),
      http.post("*/v1/task/:taskId/documents", async ({ request, params }) => {
        documentBody = {
          taskId: params.taskId,
          ...((await request.json()) as object),
        };
        return HttpResponse.json({
          slug: "collaboration-brief",
          name: "Decision brief",
          kind: "brief",
          pinned: true,
          version: 1,
          content: "",
          created_at: "2024-01-01T00:00:00Z",
          updated_at: "2024-01-01T00:00:00Z",
          author_role: "user",
          relevant_cards: [],
        });
      }),
    );
    const { user, store } = setup({
      view: "decisions",
      snapshot: makeSnapshot({
        decisions: [decision({ id: "d-2", status: "accepted" })],
      }),
    });
    const accepted = card("Decision: Evaluate checkpoint 27");
    await user.click(
      within(accepted).getByRole("button", { name: "Create task" }),
    );
    const status = await within(accepted).findByRole("status");
    expect(status).toHaveTextContent("created with a pinned brief");
    expect(taskBody).toEqual({ name: "Decision: Evaluate checkpoint 27" });
    expect(documentBody).toMatchObject({
      taskId: "task-9",
      slug: "collaboration-brief",
      kind: "brief",
      pinned: true,
    });
    const content = (documentBody as { content: string }).content;
    expect(content).toContain("Evaluate checkpoint 27");
    expect(content).toContain("Reply r-1 by Bob");
    expect(content).toContain("Decision id: d-2");
    expect(content).not.toContain("Use checkpoint 27");

    await user.click(within(status).getByRole("button", { name: "Open task" }));
    expect(JSON.stringify(store.getState().pages)).toContain("task-9");
  });

  it("sets the chat goal from an accepted decision through set_goal", async () => {
    const { user } = setup({
      view: "decisions",
      snapshot: makeSnapshot({
        decisions: [decision({ id: "d-2", status: "accepted" })],
      }),
    });
    const accepted = card("Decision: Evaluate checkpoint 27");
    await user.click(
      within(accepted).getByRole("button", { name: "Set as chat goal" }),
    );
    await waitFor(() => expect(sendChatCommand).toHaveBeenCalled());
    const call = vi.mocked(sendChatCommand).mock.calls[0];
    expect(call[0]).toBe("chat-1");
    expect(call[3]).toEqual({
      type: "set_goal",
      content: expect.stringContaining(
        "Carry out the accepted decision: Evaluate checkpoint 27",
      ) as string,
    });
  });

  it("never replaces an existing chat goal", () => {
    setup({
      view: "decisions",
      goal: "Ship the release",
      snapshot: makeSnapshot({
        decisions: [decision({ id: "d-2", status: "accepted" })],
      }),
    });
    const accepted = card("Decision: Evaluate checkpoint 27");
    const button = within(accepted).getByRole("button", {
      name: "Set as chat goal",
    });
    expect(button).toBeDisabled();
    expect(button).toHaveAccessibleDescription(
      "This chat already has a goal. Change it from the goal panel.",
    );
    expect(sendChatCommand).not.toHaveBeenCalled();
  });
});

describe("Team questions", () => {
  it("lets only frozen voters vote and reports ties and advisory results", async () => {
    const { user, send } = setup({
      view: "questions",
      snapshot: makeSnapshot({
        questions: [
          question({ id: "q-1", votes: { [BOB.id]: 0 } }),
          question({
            id: "q-2",
            body: "Who reviews the eval?",
            options: ["Bob", "Carol"],
            voters: [BOB.id, CAROL.id],
            created_at_ms: T0 - 1,
          }),
          question({
            id: "q-3",
            body: "Which optimizer?",
            options: ["Adam", "SGD"],
            votes: { [ALICE.id]: 0, [BOB.id]: 1 },
            status: "tie",
          }),
          question({
            id: "q-4",
            body: "Is the plan clear?",
            options: ["Yes", "No"],
            policy: "advisory",
            votes: { [ALICE.id]: 0 },
            status: "closed",
          }),
        ],
      }),
    });
    const open = card("Question: Which split do we report?");
    expect(within(open).getByText("Bob")).toBeInTheDocument();
    await user.click(
      within(open).getByRole("button", { name: "Vote Holdout" }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "vote",
      question_id: "q-1",
      option: 0,
    });

    const ineligible = card("Question: Who reviews the eval?");
    expect(
      within(ineligible).queryByRole("button", { name: /^Vote/ }),
    ).toBeNull();
    expect(ineligible).toHaveTextContent(
      "You are not in this question's frozen voter set.",
    );

    const tie = card("Question: Which optimizer?");
    expect(within(tie).getByText("Tie")).toBeInTheDocument();
    expect(tie).toHaveTextContent("Tie between “Adam” and “SGD”");
    expect(tie).toHaveTextContent("voters can change their votes");
    expect(within(tie).getByRole("button", { name: "Vote SGD" })).toBeEnabled();

    const advisory = card("Question: Is the plan clear?");
    expect(advisory).toHaveTextContent("it does not decide");
    expect(
      screen.queryByRole("button", { name: /approve/i }),
    ).not.toBeInTheDocument();
  });

  it("lets voters change their vote to break a tie until it resolves", async () => {
    const tied = question({
      id: "q-3",
      body: "Which optimizer?",
      options: ["Adam", "SGD"],
      votes: { [ALICE.id]: 0, [BOB.id]: 1 },
      status: "tie",
    });
    const { user, send, rerenderWith } = setup({
      view: "questions",
      snapshot: makeSnapshot({ questions: [tied] }),
    });
    const tie = card("Question: Which optimizer?");
    const mine = within(tie).getByRole("button", { name: "Vote Adam" });
    expect(mine).toHaveAttribute("aria-pressed", "true");
    expect(mine).toBeDisabled();
    await user.click(within(tie).getByRole("button", { name: "Vote SGD" }));
    expect(send).toHaveBeenCalledWith({
      type: "vote",
      question_id: "q-3",
      option: 1,
    });

    rerenderWith({
      snapshot: makeSnapshot({
        questions: [
          {
            ...tied,
            votes: { [ALICE.id]: 1, [BOB.id]: 1 },
            status: "resolved",
            result: 1,
          },
        ],
      }),
    });
    const resolved = card("Question: Which optimizer?");
    expect(within(resolved).getByText("Decided")).toBeInTheDocument();
    expect(resolved).toHaveTextContent("Decided: “SGD”.");
    expect(
      within(resolved).queryByRole("button", { name: /^Vote/ }),
    ).toBeNull();
  });

  it("keeps disagreements votable but never unknown or closed questions", () => {
    setup({
      view: "questions",
      snapshot: makeSnapshot({
        questions: [
          question({
            id: "q-5",
            body: "Ship on Friday?",
            options: ["Yes", "No"],
            policy: "unanimous",
            votes: { [ALICE.id]: 0, [BOB.id]: 1 },
            status: "disagreement",
          }),
          question({
            id: "q-6",
            body: "Migrate the store?",
            options: ["Yes", "No"],
            status: "archived" as Question["status"],
          }),
          question({
            id: "q-7",
            body: "Keep the flag?",
            options: ["Yes", "No"],
            policy: "advisory",
            status: "closed",
          }),
        ],
      }),
    });
    const disagreement = card("Question: Ship on Friday?");
    expect(disagreement).toHaveTextContent(
      "Voters disagree, so there is no unanimous answer yet. Voters can change their votes until everyone agrees.",
    );
    expect(
      within(disagreement).getByRole("button", { name: "Vote No" }),
    ).toBeEnabled();

    const unknown = card("Question: Migrate the store?");
    expect(within(unknown).queryByRole("button", { name: /^Vote/ })).toBeNull();
    expect(unknown).toHaveTextContent(
      "Voting is unavailable while this question's state is unknown.",
    );

    const closed = card("Question: Keep the flag?");
    expect(within(closed).queryByRole("button", { name: /^Vote/ })).toBeNull();
  });

  it("explains a majority without enough votes, not unanimity", async () => {
    const dave: Actor = { id: "acc-dave", name: "Dave", kind: "user" };
    const { user, send } = setup({
      view: "questions",
      snapshot: makeSnapshot({
        members: [ALICE, BOB, CAROL, dave],
        questions: [
          question({
            id: "q-8",
            body: "Which dataset version?",
            options: ["v1", "v2", "v3"],
            policy: "majority",
            voters: [ALICE.id, BOB.id, CAROL.id, dave.id],
            votes: {
              [ALICE.id]: 0,
              [BOB.id]: 0,
              [CAROL.id]: 1,
              [dave.id]: 2,
            },
            status: "disagreement",
          }),
        ],
      }),
    });
    const split = card("Question: Which dataset version?");
    expect(within(split).getByText("Disagreement")).toBeInTheDocument();
    expect(split).toHaveTextContent(
      "No option has a majority yet: it needs 3 of 4 votes. Voters can change their votes to reach a majority.",
    );
    expect(split).not.toHaveTextContent(/unanimous|everyone agrees/i);
    await user.click(within(split).getByRole("button", { name: "Vote v2" }));
    expect(send).toHaveBeenCalledWith({
      type: "vote",
      question_id: "q-8",
      option: 1,
    });
  });

  it("posts a question with a decision rule and people-only voters", async () => {
    const { user, send } = setup({ view: "question" });
    const form = screen.getByRole("form", { name: "Ask the team" });
    await user.type(
      within(form).getByRole("textbox", { name: "Question" }),
      "Which checkpoint ships?",
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Option 1" }),
      "26",
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Option 2" }),
      "27",
    );
    await user.click(within(form).getByRole("button", { name: "Add option" }));
    await user.type(
      within(form).getByRole("textbox", { name: "Option 3" }),
      "28",
    );
    await user.click(
      within(
        within(form).getByRole("radiogroup", { name: "Decision rule" }),
      ).getByRole("radio", { name: "Unanimous" }),
    );
    const voters = within(form).getByRole("group", { name: "Voters" });
    expect(within(voters).getAllByRole("checkbox")).toHaveLength(3);
    expect(
      within(voters).queryByRole("checkbox", { name: "fern-27" }),
    ).not.toBeInTheDocument();
    await user.click(within(voters).getByRole("checkbox", { name: "Carol" }));
    await user.click(
      within(form).getByRole("button", { name: "Post question" }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "question",
      message_id: "msg-1",
      body: "Which checkpoint ships?",
      options: ["26", "27", "28"],
      policy: "unanimous",
      voters: [ALICE.id, BOB.id],
    });
    expect(
      await screen.findByRole("heading", { level: 2, name: "Team questions" }),
    ).toBeInTheDocument();
  });

  it("assigns the decision to one named member", async () => {
    const { user, send } = setup({ view: "question" });
    const form = screen.getByRole("form", { name: "Ask the team" });
    await user.type(
      within(form).getByRole("textbox", { name: "Question" }),
      "Merge now?",
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Option 1" }),
      "Yes",
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Option 2" }),
      "No",
    );
    await user.click(
      within(form).getByRole("radio", { name: "Assigned person" }),
    );
    const submit = within(form).getByRole("button", { name: "Post question" });
    expect(submit).toBeDisabled();
    await user.click(
      within(
        within(form).getByRole("radiogroup", { name: "Who decides" }),
      ).getByRole("radio", { name: "Bob" }),
    );
    await user.click(submit);
    expect(send).toHaveBeenCalledWith(
      expect.objectContaining({ policy: "assigned", voters: [BOB.id] }),
    );
  });
});

describe("Team delegation and handshakes", () => {
  it("assigns a review to a member", async () => {
    const { user, send } = setup({ view: "assign" });
    const form = screen.getByRole("form", { name: "Assign or delegate" });
    const targets = within(form).getByRole("radiogroup", { name: "Assign to" });
    expect(
      within(targets).queryByRole("radio", { name: "Alice" }),
    ).not.toBeInTheDocument();
    await user.click(within(targets).getByRole("radio", { name: "Bob" }));
    await user.click(
      within(within(form).getByRole("radiogroup", { name: "Kind" })).getByRole(
        "radio",
        { name: "Review" },
      ),
    );
    await user.type(
      within(form).getByRole("textbox", { name: "Instructions" }),
      "Review the eval script",
    );
    await user.click(within(form).getByRole("button", { name: "Assign" }));
    expect(send).toHaveBeenCalledWith({
      type: "assign",
      message_id: "msg-1",
      body: "Review the eval script",
      assignee_id: BOB.id,
      kind: "review",
    });
    expect(
      await screen.findByRole("heading", {
        level: 2,
        name: "Work and handshakes",
      }),
    ).toBeInTheDocument();
  });

  it("previews exactly what an existing agent receives before sending", async () => {
    const snapshot = makeSnapshot();
    snapshot.threads[0] = {
      ...snapshot.threads[0],
      anchor: {
        kind: "code_range",
        resource: "eval.py",
        revision: "abc123",
        selection: "L10-L20",
      },
    };
    const { user, send } = setup({ view: "assign", snapshot });
    const form = screen.getByRole("form", { name: "Assign or delegate" });
    await user.click(within(form).getByRole("radio", { name: "fern-27" }));
    await user.click(within(form).getByRole("radio", { name: "Request" }));
    await user.type(
      within(form).getByRole("textbox", { name: "Instructions" }),
      "Which checkpoint are we evaluating?",
    );
    await user.click(
      within(form).getByRole("button", { name: "Preview request" }),
    );
    expect(send).not.toHaveBeenCalled();
    const preview = screen.getByRole("region", {
      name: "Outgoing request preview",
    });
    expect(preview).toHaveTextContent("fern-27");
    expect(preview).toHaveTextContent("Which checkpoint are we evaluating?");
    expect(preview).toHaveTextContent("message msg-1");
    expect(preview).toHaveTextContent("eval.py @ abc123 · L10-L20");
    expect(preview).toHaveTextContent("visible to everyone with access");
    expect(preview).not.toHaveTextContent("Use checkpoint 27");

    await user.click(
      within(preview).getByRole("button", { name: "Edit request" }),
    );
    expect(
      within(
        screen.getByRole("form", { name: "Assign or delegate" }),
      ).getByRole("textbox", { name: "Instructions" }),
    ).toHaveValue("Which checkpoint are we evaluating?");
    await user.click(screen.getByRole("button", { name: "Preview request" }));
    await user.click(screen.getByRole("button", { name: "Send to fern-27" }));
    expect(send).toHaveBeenCalledWith({
      type: "assign",
      message_id: "msg-1",
      body: "Which checkpoint are we evaluating?",
      assignee_id: FERN.id,
      kind: "request",
    });
  });

  it("starts a new worker through a real ask", async () => {
    const { user, send } = setup({ view: "assign" });
    const form = screen.getByRole("form", { name: "Assign or delegate" });
    await user.click(within(form).getByRole("radio", { name: "New worker" }));
    expect(
      within(form).queryByRole("radiogroup", { name: "Kind" }),
    ).not.toBeInTheDocument();
    await user.type(
      within(form).getByRole("textbox", { name: "Instructions" }),
      "Rerun the eval on checkpoint 27",
    );
    await user.click(
      within(form).getByRole("button", { name: "Start worker" }),
    );
    expect(send).toHaveBeenCalledWith({
      type: "ask",
      message_id: "msg-1",
      body: "Rerun the eval on checkpoint 27",
    });
  });

  it("answers assignments along the allowed transitions", async () => {
    const assignments: Assignment[] = [
      {
        id: "a-1",
        message_id: "msg-1",
        body: "Review the eval script",
        author: BOB,
        assignee: ALICE,
        kind: "review",
        status: "pending",
        created_at_ms: T0,
      },
      {
        id: "a-2",
        message_id: "msg-1",
        body: "Hand over the training run",
        author: CAROL,
        assignee: ALICE,
        kind: "handoff",
        status: "accepted",
        created_at_ms: T0 - 1,
      },
      {
        id: "a-3",
        message_id: "msg-2",
        body: "Check the holdout numbers",
        author: ALICE,
        assignee: { id: FERN.id, name: FERN.name, kind: "agent" },
        kind: "request",
        status: "pending",
        created_at_ms: T0 - 2,
      },
    ];
    const { user, send } = setup({
      view: "work",
      snapshot: makeSnapshot({ assignments }),
    });
    const mine = screen.getByRole("region", { name: "Assigned to you" });
    const review = within(mine).getByRole("article", {
      name: "Review: Review the eval script",
    });
    const sendReply = within(review).getByRole("button", {
      name: "Send reply",
    });
    expect(sendReply).toBeDisabled();
    await user.type(
      within(review).getByRole("textbox", { name: "Reply" }),
      "Looking now",
    );
    await user.click(sendReply);
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-1",
      status: "replied",
      body: "Looking now",
    });
    await user.click(within(review).getByRole("button", { name: "Accept" }));
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-1",
      status: "accepted",
    });

    const handoff = within(mine).getByRole("article", {
      name: "Handoff: Hand over the training run",
    });
    expect(
      within(handoff).queryByRole("button", { name: "Accept" }),
    ).not.toBeInTheDocument();
    await user.click(
      within(handoff).getByRole("button", { name: "Mark done" }),
    );
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-2",
      status: "done",
    });

    const requested = screen.getByRole("region", { name: "Requested by you" });
    const agentRequest = within(requested).getByRole("article", {
      name: "Request: Check the holdout numbers",
    });
    expect(
      within(agentRequest).queryByRole("button", { name: "Accept" }),
    ).toBeNull();
    expect(agentRequest).toHaveTextContent("through project mail");
  });

  it("keeps a reply typed while a response is in flight, then sends it and marks done", async () => {
    const pending: Assignment = {
      id: "a-1",
      message_id: "msg-1",
      body: "Review the eval script",
      author: BOB,
      assignee: ALICE,
      kind: "review",
      status: "pending",
      created_at_ms: T0,
    };
    const { user, send, rerenderWith } = setup({
      view: "work",
      snapshot: makeSnapshot({ assignments: [pending] }),
    });
    let finishAccept: () => void = () => undefined;
    send.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishAccept = resolve;
        }),
    );
    const review = () => card("Review: Review the eval script");

    await user.click(within(review()).getByRole("button", { name: "Accept" }));
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-1",
      status: "accepted",
    });
    await user.type(
      within(review()).getByRole("textbox", { name: "Reply" }),
      "On it, results by noon",
    );
    finishAccept();
    expect(await within(review()).findByRole("status")).toHaveTextContent(
      "Accepted.",
    );
    expect(
      within(review()).getByRole("textbox", { name: "Reply" }),
    ).toHaveValue("On it, results by noon");

    rerenderWith({
      snapshot: makeSnapshot({
        assignments: [{ ...pending, status: "accepted" }],
      }),
    });
    const sendReply = within(review()).getByRole("button", {
      name: "Send reply",
    });
    expect(sendReply).toBeEnabled();
    await user.click(sendReply);
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-1",
      status: "replied",
      body: "On it, results by noon",
    });
    await waitFor(() =>
      expect(
        within(review()).getByRole("textbox", { name: "Reply" }),
      ).toHaveValue(""),
    );

    rerenderWith({
      snapshot: makeSnapshot({
        assignments: [
          { ...pending, status: "replied", reply: "On it, results by noon" },
        ],
      }),
    });
    await user.click(
      within(review()).getByRole("button", { name: "Mark done" }),
    );
    expect(send).toHaveBeenLastCalledWith({
      type: "respond",
      assignment_id: "a-1",
      status: "done",
    });
    expect(send).toHaveBeenCalledTimes(3);
  });

  it("routes run approvals to their owner and lets the requester cancel", async () => {
    const runs: Run[] = [
      {
        id: "run-1",
        thread_id: "t-1",
        question_id: "r-1",
        requester_id: ALICE.id,
        status: "waiting",
        mode: "independent",
        models: ["gpt-5"],
        turns: 2,
        turn_cap: 100,
        approval: {
          id: "ap-1",
          text: "Run shell: python eval.py",
          owner_id: ALICE.id,
          can_take_over: false,
        },
      },
      {
        id: "run-2",
        thread_id: "t-2",
        question_id: "r-3",
        requester_id: BOB.id,
        status: "running",
        mode: "discussion",
        models: ["claude"],
        turns: 5,
        turn_cap: 100,
        approval: {
          id: "ap-2",
          text: "Edit eval.py",
          owner_id: BOB.id,
          can_take_over: true,
        },
      },
    ];
    const { user, send } = setup({
      view: "work",
      snapshot: makeSnapshot({ runs }),
    });
    const waiting = card("Run waiting");
    await user.click(within(waiting).getByRole("button", { name: "Approve" }));
    expect(send).toHaveBeenLastCalledWith({
      type: "approve",
      run_id: "run-1",
      approval_id: "ap-1",
    });
    await user.click(
      within(waiting).getByRole("button", { name: "Cancel run" }),
    );
    expect(send).toHaveBeenLastCalledWith({
      type: "cancel_run",
      run_id: "run-1",
    });

    const running = card("Run running");
    expect(
      within(running).queryByRole("button", { name: "Approve" }),
    ).toBeNull();
    expect(
      within(running).queryByRole("button", { name: "Cancel run" }),
    ).toBeNull();
    await user.click(
      within(running).getByRole("button", { name: "Take over" }),
    );
    expect(send).toHaveBeenLastCalledWith({
      type: "takeover",
      run_id: "run-2",
      approval_id: "ap-2",
    });
  });

  it("starts a previewed request from the project agent list", async () => {
    const { user } = setup({ view: "work" });
    const agents = screen.getByRole("region", { name: "Project agents" });
    await user.click(
      within(agents).getByRole("button", { name: "Send request to fern-27" }),
    );
    const form = screen.getByRole("form", { name: "Assign or delegate" });
    expect(within(form).getByRole("radio", { name: "fern-27" })).toBeChecked();
    expect(within(form).getByRole("radio", { name: "Request" })).toBeChecked();
  });
});

describe("Team identity", () => {
  it("drops drafts when the signed-in account changes", async () => {
    const { user, rerenderWith } = setup({ view: "propose" });
    await user.type(
      screen.getByRole("textbox", { name: "Decision" }),
      "Alice's private draft",
    );
    rerenderWith({ snapshot: makeSnapshot({ me: BOB }) });
    expect(screen.getByRole("textbox", { name: "Decision" })).toHaveValue("");
  });
});
