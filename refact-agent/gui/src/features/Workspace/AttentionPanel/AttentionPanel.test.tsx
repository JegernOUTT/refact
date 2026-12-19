import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { onTestFinished } from "vitest";
import { act } from "react-dom/test-utils";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import {
  coordinationBusFixture,
  renderOnBus,
} from "../WorkPanel/coordinationBusTestFixture";
import {
  eventBusSlice,
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import {
  peekSupervisionRequest,
  resetSupervisionRequests,
} from "../WorkPanel/supervisionNavigation";
import { AttentionPanel, type AttentionPanelProps } from "./AttentionPanel";
import {
  SEEN_DECISIONS_LIMIT,
  admitSnapshot,
  alertCopy,
  alertPermission,
  decisionKey,
} from "./attentionNotifications";
import {
  PENDING_QUESTION_ANCHOR,
  PENDING_QUESTION_ASKED_AT,
  PENDING_QUESTION_CHAT,
  PROMPT_REVEAL_ATTEMPTS,
  PROMPT_REVEAL_INTERVAL_MS,
  cancelPromptReveal,
} from "./attentionRouting";
import type {
  AttentionDelivery,
  AttentionEntry,
  AttentionQueue,
} from "../../../services/refact/attentionTypes";
import type { PendingQuestionSet } from "../../../services/refact/types";

afterEach(() => {
  cancelPromptReveal();
});

const renderPanel = (props: AttentionPanelProps = {}) =>
  renderOnBus(<AttentionPanel {...props} />);

function renderWithChat(
  props: AttentionPanelProps,
  chat: { id: string; title: string; pending: PendingQuestionSet[] },
) {
  const base = createDefaultChatState();
  const runtime = Object.values(base.threads)[0];
  const view = render(<AttentionPanel {...props} />, {
    preloadedState: {
      config: {
        host: "web",
        engineServed: true,
        lspPort: 8001,
        themeProps: {},
      },
      chat: {
        ...base,
        threads: {
          ...base.threads,
          [chat.id]: {
            ...runtime,
            thread: {
              ...runtime.thread,
              id: chat.id,
              title: chat.title,
              pending_questions: chat.pending,
            },
          },
        },
      },
    },
  });
  view.store.dispatch(startEventBus());
  onTestFinished(() => {
    view.store.dispatch(stopEventBus());
  });
  return view;
}

function queueHandler(payload: Record<string, unknown> | AttentionQueue) {
  return coordinationBusFixture([{ topic: "attention", payload }]);
}

const delivery = (
  overrides: Partial<AttentionDelivery> = {},
): AttentionDelivery => ({
  chat_id: "chat-a",
  tool_call_id: "call-1",
  question_id: "ship",
  asked_at_ms: 1_000,
  ...overrides,
});

/** A pending question card as the chat transcript marks it. */
function promptCard(target: AttentionDelivery, label = "Answer") {
  const card = document.createElement("section");
  card.setAttribute(PENDING_QUESTION_CHAT, target.chat_id);
  card.setAttribute(PENDING_QUESTION_ANCHOR, target.tool_call_id);
  card.setAttribute(PENDING_QUESTION_ASKED_AT, String(target.asked_at_ms));
  const input = document.createElement("input");
  input.setAttribute("aria-label", label);
  card.append(input);
  const scroll = vi.fn();
  card.scrollIntoView = scroll;
  onTestFinished(() => card.remove());
  return { card, input, scroll };
}

const entry = (overrides: Partial<AttentionEntry> = {}): AttentionEntry => ({
  question_id: "q1",
  text: "Ship it?",
  kind: "user_input",
  priority: "normal",
  state: "waiting",
  rank: 1,
  rank_reason: "1 run blocked · normal priority",
  blocked_runs: 1,
  waiters: ["agent-one"],
  asked_by: "agent-one",
  merged_waiters: [],
  presented: false,
  irreversible: false,
  default_answer: null,
  default_used: null,
  settled_at_ms: null,
  project: "/project",
  asked_at_ms: 1_000,
  ...overrides,
});

const queue = (overrides: Partial<AttentionQueue> = {}): AttentionQueue => ({
  waiting: [],
  settled: [],
  outstanding: 0,
  cap: 8,
  batch_window_ms: 1_000,
  default_timeout_secs: 60,
  silent_defaults: 0,
  generated_at_ms: 2_000,
  ...overrides,
});

describe("Attention panel", () => {
  it("renders an explicit unavailable state rather than an empty success", async () => {
    let ready = false;
    coordinationBusFixture([], ({ topic }) =>
      topic !== "attention"
        ? undefined
        : ready
          ? { topic, payload: queue() }
          : { topic, type: "unavailable", payload: { code: "unavailable" } },
    );
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Attention queue unavailable",
    );
    ready = true;
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(
      await screen.findByText("Nothing is waiting on you"),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("Waiting questions")).toBeNull();
  });

  it("says nothing is waiting when nothing is waiting", async () => {
    queueHandler(queue());
    renderPanel();
    expect(
      await screen.findByText("Nothing is waiting on you"),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("Silent defaults")).toBeNull();
  });

  it("ranks one question first and names the reason for the rank", async () => {
    queueHandler(queue({ waiting: [entry()], outstanding: 1 }));
    renderPanel();
    expect(await screen.findByText("Rank 1")).toBeInTheDocument();
    expect(screen.queryByText(/Defaults to/)).not.toBeInTheDocument();
    expect(screen.getByLabelText("Rank reason 1")).toHaveTextContent(
      "1 run blocked · normal priority",
    );
  });

  it("ranks many questions by blocked work and shows the same order for the same input", async () => {
    const page = queue({
      outstanding: 3,
      waiting: [
        entry({
          question_id: "crowded",
          text: "Crowded?",
          rank: 1,
          blocked_runs: 3,
          rank_reason: "3 runs blocked · normal priority",
          waiters: ["agent-one", "agent-two", "agent-three"],
          merged_waiters: ["agent-two", "agent-three"],
        }),
        entry({
          question_id: "urgent",
          text: "Urgent?",
          rank: 2,
          priority: "blocking",
          rank_reason:
            "1 run blocked · blocking priority skips the batching window",
        }),
        entry({ question_id: "lonely", text: "Lonely?", rank: 3 }),
      ],
    });
    queueHandler(page);
    const { unmount } = renderPanel();
    const order = async () =>
      (await screen.findAllByText(/^Rank \d+$/)).map(
        (node) => node.textContent,
      );
    expect(await order()).toEqual(["Rank 1", "Rank 2", "Rank 3"]);
    const deduped = screen.getByLabelText("Deduped into crowded");
    expect(deduped).toHaveTextContent("Asked by agent-one");
    expect(deduped).toHaveTextContent(
      "agent-two was merged into this same question",
    );
    unmount();

    queueHandler(page);
    renderPanel();
    expect(await order()).toEqual(["Rank 1", "Rank 2", "Rank 3"]);
  });

  it("marks a question that timed out into its default as exactly that", async () => {
    queueHandler(
      queue({
        silent_defaults: 1,
        settled: [
          entry({
            question_id: "renamed",
            text: "Rename the branch?",
            state: "defaulted",
            priority: "low",
            rank: 0,
            default_answer: "keep the name",
            default_used: "keep the name",
            settled_at_ms: 3_000,
          }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByLabelText("Silent defaults")).toHaveTextContent(
      "1 question timed out into a default instead of being answered",
    );
    expect(
      screen.getByText(/was applied without your consent/),
    ).toHaveTextContent(
      'The documented default "keep the name" was applied without your consent',
    );
    expect(screen.getByText("Answered by timeout")).toBeInTheDocument();
  });

  it("never shows an answered question as a silent default", async () => {
    queueHandler(
      queue({
        settled: [
          entry({
            question_id: "answered",
            text: "Ship it?",
            state: "answered",
            rank: 0,
            settled_at_ms: 3_000,
          }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByText("Ship it?")).toBeInTheDocument();
    expect(screen.queryByLabelText("Silent defaults")).toBeNull();
    expect(screen.queryByText(/without your consent/)).toBeNull();
  });

  it("refuses a snapshot that reports a default without naming what was applied", async () => {
    queueHandler(
      queue({
        silent_defaults: 1,
        settled: [
          entry({
            question_id: "renamed",
            state: "defaulted",
            rank: 0,
            settled_at_ms: 3_000,
          }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Attention queue unavailable",
    );
  });

  it("refuses a snapshot that merges the asker into its own question", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [
          entry({ asked_by: "agent-one", merged_waiters: ["agent-one"] }),
        ],
      }),
    );
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Attention queue unavailable",
    );
  });

  it("still refuses null required fields rather than treating them as an empty queue", async () => {
    queueHandler({
      ...queue({ waiting: [entry()], outstanding: 1 }),
      cap: null,
    });
    renderPanel();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "unreadable snapshot",
    );
    expect(screen.queryByText("Ship it?")).not.toBeInTheDocument();
  });

  it("says the human is saturated when the cap is reached", async () => {
    queueHandler(queue({ waiting: [entry()], outstanding: 8, cap: 8 }));
    renderPanel();
    expect(
      await screen.findByText(/new low-priority questions are refused/),
    ).toBeInTheDocument();
  });
  it("opens the chat the engine routed the question to and reveals that exact prompt", async () => {
    const target = delivery();
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ question_id: "ship", deliveries: [target] })],
      }),
    );
    // Same tool call in another chat of a split view, and an older ask of the
    // same tool call in the right chat: neither may be revealed.
    const otherChat = promptCard(delivery({ chat_id: "chat-b" }), "Other chat");
    const olderAsk = promptCard(delivery({ asked_at_ms: 999 }), "Older ask");
    document.body.append(otherChat.card, olderAsk.card);
    const live = promptCard(target, "Live prompt");
    const onOpenChat = vi.fn(() => {
      // The chat mounts after navigation, not synchronously.
      setTimeout(() => document.body.append(live.card), 20);
    });
    renderPanel({ onOpenChat });
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Open question in chat chat-a",
      }),
    );
    expect(onOpenChat).toHaveBeenCalledTimes(1);
    expect(onOpenChat).toHaveBeenCalledWith("chat-a");
    expect(
      await screen.findByText(
        "The question is open in its chat. Answer it there.",
        undefined,
        { timeout: 3_000 },
      ),
    ).toBeInTheDocument();
    expect(live.scroll).toHaveBeenCalledTimes(1);
    expect(live.input).toHaveFocus();
    expect(otherChat.scroll).not.toHaveBeenCalled();
    expect(olderAsk.scroll).not.toHaveBeenCalled();
  });

  it("says so when the opened chat never shows the prompt instead of claiming success", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ deliveries: [delivery()] })],
      }),
    );
    const onOpenChat = vi.fn();
    renderPanel({ onOpenChat });
    const open = await screen.findByRole("button", {
      name: "Open question in chat chat-a",
    });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    onTestFinished(() => {
      vi.useRealTimers();
    });
    fireEvent.click(open);
    expect(
      screen.getByText("Opening the chat that holds this question…"),
    ).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(
      (PROMPT_REVEAL_ATTEMPTS + 1) * PROMPT_REVEAL_INTERVAL_MS,
    );
    vi.useRealTimers();
    expect(onOpenChat).toHaveBeenCalledWith("chat-a");
    expect(
      await screen.findByText(/did not appear on screen/),
    ).toBeInTheDocument();
    expect(screen.queryByText(/is open in its chat/)).toBeNull();
  });

  it("names the chat by its title and refuses a prompt that chat already settled", async () => {
    const target = delivery();
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ deliveries: [target] })],
      }),
    );
    const onOpenChat = vi.fn();
    renderWithChat(
      { onOpenChat },
      {
        id: "chat-a",
        title: "Fix the login flow",
        pending: [
          {
            tool_call_id: "call-1",
            asked_at_ms: 1_000,
            status: "answered",
            questions: [{ id: "ship", type: "yes_no", text: "Ship it?" }],
          },
        ],
      },
    );
    const open = await screen.findByRole("button", {
      name: "Open question in Fix the login flow",
    });
    expect(open).toBeDisabled();
    expect(open).toHaveAccessibleDescription(
      "Already settled in that chat. The queue updates once the engine confirms it.",
    );
    fireEvent.click(open);
    expect(onOpenChat).not.toHaveBeenCalled();
  });

  it("keeps a prompt the loaded chat still shows as pending openable", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ deliveries: [delivery()] })],
      }),
    );
    const onOpenChat = vi.fn();
    renderWithChat(
      { onOpenChat },
      {
        id: "chat-a",
        title: "Fix the login flow",
        pending: [
          {
            tool_call_id: "call-1",
            asked_at_ms: 1_000,
            status: "pending",
            questions: [{ id: "ship", type: "yes_no", text: "Ship it?" }],
          },
        ],
      },
    );
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Open question in Fix the login flow",
      }),
    );
    expect(onOpenChat).toHaveBeenCalledWith("chat-a");
  });

  it.each([
    [
      "the engine reports no routes",
      { deliveries: undefined },
      true,
      "This engine does not report which chat holds this question, so it cannot be opened from here.",
    ],
    [
      "no live prompt holds the question",
      { deliveries: [] },
      true,
      "No chat prompt holds this question, so there is nothing to open. It is answered where it was asked.",
    ],
    [
      "the view cannot open chats",
      { deliveries: [delivery()] },
      false,
      "Chats cannot be opened from this view.",
    ],
  ])(
    "disables opening with the reason when %s",
    async (_case, overrides: Partial<AttentionEntry>, navigable, reason) => {
      queueHandler(queue({ outstanding: 1, waiting: [entry(overrides)] }));
      const onOpenChat = vi.fn();
      renderPanel(navigable ? { onOpenChat } : {});
      const open = await screen.findByRole("button", { name: "Open question" });
      expect(open).toBeDisabled();
      expect(open).toHaveAccessibleDescription(reason);
      fireEvent.click(open);
      expect(onOpenChat).not.toHaveBeenCalled();
    },
  );

  it("refuses a chat id the link parser would not accept rather than guessing one", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ deliveries: [delivery({ chat_id: "../chat-a" })] })],
      }),
    );
    const onOpenChat = vi.fn();
    renderPanel({ onOpenChat });
    const open = await screen.findByRole("button", {
      name: /^Open question in chat/,
    });
    expect(open).toBeDisabled();
    expect(open).toHaveAccessibleDescription(
      "This chat id cannot be opened as a link.",
    );
  });

  it("labels an approval as an approval and routes it to the chat that holds it", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [
          entry({
            kind: "permission_escalation",
            priority: "blocking",
            text: "Run the migration?",
            deliveries: [
              delivery({
                chat_id: "parent-chat",
                tool_call_id: "agent-approval:req-1",
                question_id: "req-1",
              }),
            ],
          }),
        ],
      }),
    );
    const onOpenChat = vi.fn();
    renderPanel({ onOpenChat });
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Review approval in chat parent-chat",
      }),
    );
    expect(onOpenChat).toHaveBeenCalledWith("parent-chat");
    expect(screen.getByText(/Permission escalation/)).toBeInTheDocument();
  });

  it("offers one route per live prompt of a deduplicated question", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [
          entry({
            blocked_runs: 2,
            waiters: ["agent-one", "agent-two"],
            merged_waiters: ["agent-two"],
            rank_reason: "2 runs blocked · normal priority",
            deliveries: [
              delivery(),
              delivery({ chat_id: "chat-b", tool_call_id: "call-2" }),
            ],
          }),
        ],
      }),
    );
    const onOpenChat = vi.fn();
    renderPanel({ onOpenChat });
    const routes = await screen.findByRole("list", {
      name: "Where to answer",
    });
    expect(
      within(routes)
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual(["Open question in chat chat-a", "Open question in chat chat-b"]);
    expect(
      screen.getByText("1 duplicate merged · one answer settles all 2"),
    ).toBeInTheDocument();
    expect(screen.getByText(/blocks 2 runs/)).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Open question in chat chat-b" }),
    );
    expect(onOpenChat).toHaveBeenCalledWith("chat-b");
  });

  it("never offers to open a settled question, even if a snapshot names a route", async () => {
    queueHandler(
      queue({
        settled: [
          entry({
            state: "answered",
            rank: 0,
            settled_at_ms: 3_000,
            deliveries: [delivery()],
          }),
        ],
      }),
    );
    renderPanel({ onOpenChat: vi.fn() });
    expect(await screen.findByText("Ship it?")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Open question/ })).toBeNull();
  });

  it("shows how long a question waited, the work it blocks, and when its default lands", async () => {
    const now = Date.now();
    queueHandler(
      queue({
        outstanding: 1,
        default_timeout_secs: 600,
        waiting: [
          entry({
            priority: "low",
            asked_at_ms: now - 5 * 60_000 - 30_000,
            default_answer: "keep the name",
            presented: false,
            rank_reason: "1 run blocked · low priority, refused when saturated",
          }),
        ],
      }),
    );
    renderPanel();
    expect(
      await screen.findByText(
        "User input · blocks 1 run · waiting 5 min · held for the next batch",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        'Defaults to "keep the name" in 4 min if nobody answers.',
      ),
    ).toBeInTheDocument();
  });

  it("orders waiting questions by the engine rank even if they arrive out of order", async () => {
    queueHandler(
      queue({
        outstanding: 2,
        waiting: [
          entry({ question_id: "second", text: "Second?", rank: 2 }),
          entry({ question_id: "first", text: "First?", rank: 1 }),
        ],
      }),
    );
    renderPanel();
    const list = await screen.findByRole("list", { name: "Waiting questions" });
    expect(
      within(list)
        .getAllByText(/^Rank \d+$/)
        .map((node) => node.textContent),
    ).toEqual(["Rank 1", "Rank 2"]);
    expect(screen.getByText("2 waiting")).toBeInTheDocument();
  });

  it("brings a requested question into focus and says when it is gone", async () => {
    queueHandler(
      queue({
        outstanding: 2,
        waiting: [
          entry({ question_id: "first", text: "First?", rank: 1 }),
          entry({ question_id: "second", text: "Second?", rank: 2 }),
        ],
      }),
    );
    const { unmount } = renderPanel({ focusQuestionId: "second" });
    const focused = await screen.findByRole("listitem", { name: "Second?" });
    expect(focused).toHaveAttribute("aria-current", "true");
    expect(
      screen.getByRole("listitem", { name: "First?" }),
    ).not.toHaveAttribute("aria-current");
    unmount();
    queueHandler(queue({ outstanding: 1, waiting: [entry()] }));
    renderPanel({ focusQuestionId: "gone" });
    expect(
      await screen.findByText(
        "The requested question is no longer in the attention queue.",
      ),
    ).toBeInTheDocument();
  });

  it("renders a withdrawn question as settled instead of refusing the snapshot", async () => {
    queueHandler(
      queue({
        settled: [entry({ state: "withdrawn", rank: 0, settled_at_ms: 3_000 })],
      }),
    );
    renderPanel();
    expect(
      await screen.findByRole("region", { name: "Settled without you" }),
    ).toHaveTextContent("Withdrawn");
  });

  it("refuses a snapshot whose route is malformed rather than opening a wrong chat", async () => {
    queueHandler(
      queue({
        outstanding: 1,
        waiting: [entry({ deliveries: [delivery({ chat_id: " " })] })],
      }),
    );
    renderPanel({ onOpenChat: vi.fn() });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Attention queue unavailable",
    );
  });
});

type FakeAlert = {
  title: string;
  options?: { body?: string; tag?: string };
  onclick: ((event: Event) => unknown) | null;
  close: ReturnType<typeof vi.fn>;
};

/** A stand-in for the browser Notification API, recording what was shown. */
function installNotifications(
  initial: string,
  granted = "granted",
  refuse?: Error,
) {
  const shown: FakeAlert[] = [];
  const requestPermission = vi.fn(() => {
    FakeNotification.permission = granted;
    return Promise.resolve(granted);
  });
  class FakeNotification implements FakeAlert {
    static permission = initial;
    static requestPermission = requestPermission;
    title: string;
    options?: { body?: string; tag?: string };
    onclick: ((event: Event) => unknown) | null = null;
    close = vi.fn();
    constructor(title: string, options?: { body?: string; tag?: string }) {
      if (refuse) throw refuse;
      this.title = title;
      this.options = options;
      shown.push(this);
    }
  }
  vi.stubGlobal("Notification", FakeNotification);
  return { shown, requestPermission };
}

describe("Attention desktop alerts", () => {
  let hidden = false;
  const setBackground = (value: boolean) => {
    hidden = value;
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
  };
  const first = entry({ question_id: "q1", presented: true });
  const second = entry({
    question_id: "q2",
    text: "Deploy to prod?",
    kind: "plan_approval",
    asked_by: "agent-secret",
    waiters: ["agent-secret"],
    project: "/private/project",
    rank: 2,
    presented: true,
    deliveries: [delivery({ chat_id: "chat-secret", question_id: "q2" })],
  });
  const page = (waiting: AttentionEntry[], cap = 8) =>
    queue({ waiting, outstanding: waiting.length, cap });

  beforeEach(() => {
    hidden = false;
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() =>
      hidden ? "hidden" : "visible",
    );
    vi.spyOn(document, "hasFocus").mockImplementation(() => !hidden);
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    resetSupervisionRequests();
  });

  async function enableAlerts() {
    fireEvent.click(
      await screen.findByRole("button", { name: "Turn on desktop alerts" }),
    );
    await screen.findByRole("button", { name: "Turn off desktop alerts" });
  }

  /** Push a snapshot and wait until the panel shows its distinct cap. */
  async function deliver(
    bus: ReturnType<typeof queueHandler>,
    waiting: AttentionEntry[],
    cap: number,
  ) {
    act(() => bus.push({ topic: "attention", payload: page(waiting, cap) }));
    expect(
      await screen.findByText(new RegExp(`of ${cap} allowed`)),
    ).toBeInTheDocument();
  }

  it("is not offered where the browser or host has no notification API", async () => {
    queueHandler(page([first]));
    renderPanel();
    expect(
      await screen.findByText(
        "Desktop alerts are not available in this window.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Turn on desktop alerts" }),
    ).toBeNull();
    const api = { permission: "granted", requestPermission: () => undefined };
    expect(alertPermission("web", { Notification: api })).toBe("granted");
    expect(alertPermission("vscode", { Notification: api })).toBe(
      "unsupported",
    );
    expect(alertPermission("jetbrains", { Notification: api })).toBe(
      "unsupported",
    );
    expect(
      alertPermission("web", { Notification: api, isSecureContext: false }),
    ).toBe("unsupported");
    expect(alertPermission("web", {})).toBe("unsupported");
  });

  it("asks for permission only from a click and stays off when the browser refuses", async () => {
    const { shown, requestPermission } = installNotifications(
      "default",
      "denied",
    );
    const bus = queueHandler(page([first]));
    renderPanel();
    expect(
      await screen.findByText(/Desktop alerts are off/),
    ).toBeInTheDocument();
    expect(requestPermission).not.toHaveBeenCalled();
    fireEvent.click(
      screen.getByRole("button", { name: "Turn on desktop alerts" }),
    );
    expect(
      await screen.findByText(/Desktop alerts are blocked for this site/),
    ).toBeInTheDocument();
    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(
      screen.queryByRole("button", { name: "Turn on desktop alerts" }),
    ).toBeNull();
    setBackground(true);
    await deliver(bus, [first, second], 9);
    expect(shown).toEqual([]);
  });

  it("alerts once for a new decision while backgrounded, naming no content", async () => {
    const { shown, requestPermission } = installNotifications("default");
    const bus = queueHandler(page([first]));
    const onOpenChat = vi.fn();
    renderPanel({ onOpenChat });
    const scope = await screen.findByRole("region", {
      name: "Supervision scope",
    });
    expect(within(scope).getByText("Live")).toBeInTheDocument();
    expect(within(scope).getByText("Server-wide queue")).toBeInTheDocument();
    expect(within(scope).getByText("Alerts: this device")).toBeInTheDocument();
    await enableAlerts();
    expect(requestPermission).toHaveBeenCalledTimes(1);
    expect(shown).toEqual([]);

    setBackground(true);
    await deliver(bus, [first, second], 9);
    await waitFor(() => expect(shown).toHaveLength(1));
    const [alert] = shown;
    expect(alert.title).toBe("Refact: a new decision is waiting");
    expect(alert.options?.body).toBe(
      "Open Attention to review. It is an approval. Nothing is answered until you choose.",
    );
    const words = `${alert.title} ${alert.options?.body ?? ""}`;
    for (const secret of [
      "Deploy to prod?",
      "agent-secret",
      "chat-secret",
      "/private/project",
      "q2",
      "project-test",
    ])
      expect(words).not.toContain(secret);
    expect(
      screen.getByText(/The last alert covered 1 new decision\./),
    ).toBeInTheDocument();

    // Replays, refreshes and a decision briefly missing from a snapshot are
    // not new decisions.
    await deliver(bus, [first, second], 10);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh attention queue" }),
    );
    await waitFor(() =>
      expect(screen.queryByText("Deploy to prod?")).toBeNull(),
    );
    await deliver(bus, [first, second], 11);
    expect(shown).toHaveLength(1);
    expect(onOpenChat).not.toHaveBeenCalled();
  });

  it("never alerts for the first snapshot, what was already waiting, what was seen, or what is held", async () => {
    const { shown, requestPermission } = installNotifications("granted");
    hidden = true;
    const bus = queueHandler(page([first, second]));
    renderPanel();
    await screen.findByText("Deploy to prod?");
    await enableAlerts();
    expect(requestPermission).not.toHaveBeenCalled();
    await deliver(bus, [first, second], 9);
    expect(shown).toEqual([]);

    setBackground(false);
    const third = entry({ question_id: "q3", text: "Seen?", presented: true });
    await deliver(bus, [first, second, third], 10);
    setBackground(true);
    await deliver(bus, [first, second, third], 11);
    expect(shown).toEqual([]);

    const held = entry({ question_id: "q4", text: "Held?", rank: 4 });
    await deliver(bus, [first, second, third, held], 12);
    expect(shown).toEqual([]);
    await deliver(
      bus,
      [first, second, third, { ...held, presented: true }],
      13,
    );
    await waitFor(() => expect(shown).toHaveLength(1));
  });

  it("returns to the Attention view on click without opening or answering a prompt", async () => {
    const { shown } = installNotifications("granted");
    const bus = queueHandler(page([first]));
    const onOpenChat = vi.fn();
    const { store } = renderPanel({ onOpenChat });
    await enableAlerts();
    setBackground(true);
    await deliver(bus, [first, second], 9);
    await waitFor(() => expect(shown).toHaveLength(1));
    const focus = vi.spyOn(window, "focus").mockImplementation(() => undefined);
    hidden = false;
    act(() => {
      shown[0].onclick?.(new Event("click"));
    });
    expect(focus).toHaveBeenCalled();
    expect(shown[0].close).toHaveBeenCalled();
    expect(peekSupervisionRequest()).toMatchObject({
      view: "attention",
      eventId: "q2",
    });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "agents",
    });
    expect(
      await screen.findByText(
        /Opened from a desktop alert\. Nothing was answered/,
      ),
    ).toBeInTheDocument();
    expect(onOpenChat).not.toHaveBeenCalled();
  });

  it("pauses while the queue is stale and resumes once live", async () => {
    const { shown } = installNotifications("granted");
    const bus = queueHandler(page([first]));
    const { store } = renderPanel();
    await enableAlerts();
    setBackground(true);
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "reconnecting" }),
      );
    });
    expect(await screen.findByText("Stale")).toBeInTheDocument();
    expect(
      screen.getByText(/paused while the queue is stale/),
    ).toBeInTheDocument();
    await deliver(bus, [first, second], 9);
    expect(shown).toEqual([]);
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "connected" }),
      );
    });
    expect(await screen.findByText("Live")).toBeInTheDocument();
    await waitFor(() => expect(shown).toHaveLength(1));
  });

  it("withdraws alerts and consent when the identity changes, when turned off and when closed", async () => {
    const { shown, requestPermission } = installNotifications("granted");
    const bus = queueHandler(page([first]));
    const { store, unmount } = renderPanel();
    await enableAlerts();
    const original = store.getState().eventBus.identity;
    if (!original) throw new Error("Missing event bus identity");
    setBackground(true);
    await deliver(bus, [first, second], 9);
    await waitFor(() => expect(shown).toHaveLength(1));

    act(() => {
      store.dispatch(
        eventBusSlice.actions.helloReceived({
          kind: "worker",
          instance_id: "worker-other",
          project_id: "project-test",
        }),
      );
    });
    expect(
      await screen.findByRole("button", { name: "Turn on desktop alerts" }),
    ).toBeInTheDocument();
    expect(shown[0].close).toHaveBeenCalled();
    act(() => {
      store.dispatch(eventBusSlice.actions.helloReceived(original));
    });
    expect(
      screen.getByRole("button", { name: "Turn on desktop alerts" }),
    ).toBeInTheDocument();
    act(() => {
      shown[0].onclick?.(new Event("click"));
    });
    expect(peekSupervisionRequest()).toBeNull();
    const third = entry({ question_id: "q3", text: "Third?", presented: true });
    await deliver(bus, [first, second, third], 10);
    expect(shown).toHaveLength(1);

    await enableAlerts();
    expect(requestPermission).not.toHaveBeenCalled();
    const fourth = entry({
      question_id: "q4",
      text: "Fourth?",
      presented: true,
    });
    await deliver(bus, [first, second, third, fourth], 11);
    await waitFor(() => expect(shown).toHaveLength(2));

    fireEvent.click(
      screen.getByRole("button", { name: "Turn off desktop alerts" }),
    );
    expect(shown[1].close).toHaveBeenCalled();
    act(() => {
      shown[1].onclick?.(new Event("click"));
    });
    expect(peekSupervisionRequest()).toBeNull();
    const fifth = entry({ question_id: "q5", text: "Fifth?", presented: true });
    await deliver(bus, [first, second, third, fourth, fifth], 12);
    expect(shown).toHaveLength(2);

    await enableAlerts();
    const sixth = entry({ question_id: "q6", text: "Sixth?", presented: true });
    await deliver(bus, [first, second, third, fourth, fifth, sixth], 13);
    await waitFor(() => expect(shown).toHaveLength(3));
    unmount();
    expect(shown[2].close).toHaveBeenCalled();
  });

  it("rejects stale clicks and drops settled decisions from counts and targets", async () => {
    const { shown } = installNotifications("granted");
    const bus = queueHandler(page([first]));
    renderPanel();
    await enableAlerts();
    setBackground(true);
    const focus = vi.spyOn(window, "focus").mockImplementation(() => undefined);
    await deliver(bus, [first, second], 9);
    await waitFor(() => expect(shown).toHaveLength(1));

    // q2 was answered elsewhere: the next alert counts only q3.
    const third = entry({
      question_id: "q3",
      text: "Third?",
      rank: 3,
      presented: true,
    });
    await deliver(bus, [first, third], 10);
    await waitFor(() => expect(shown).toHaveLength(2));
    expect(shown[1].title).toBe("Refact: a new decision is waiting");
    expect(shown[0].close).toHaveBeenCalled();
    act(() => {
      shown[0].onclick?.(new Event("click"));
    });
    expect(peekSupervisionRequest()).toBeNull();
    expect(focus).not.toHaveBeenCalled();

    const fourth = entry({
      question_id: "q4",
      text: "Fourth?",
      rank: 4,
      presented: true,
    });
    await deliver(bus, [first, third, fourth], 11);
    await waitFor(() => expect(shown).toHaveLength(3));
    expect(shown[2].title).toBe("Refact: 2 new decisions are waiting");
    await deliver(bus, [first, fourth], 12);
    expect(shown[2].close).not.toHaveBeenCalled();
    act(() => {
      shown[2].onclick?.(new Event("click"));
    });
    expect(focus).toHaveBeenCalledTimes(1);
    expect(peekSupervisionRequest()).toMatchObject({
      view: "attention",
      eventId: "q4",
    });
    resetSupervisionRequests();

    // Once everything an alert reported is settled, the alert is withdrawn.
    setBackground(true);
    const fifth = entry({ question_id: "q5", text: "Fifth?", presented: true });
    await deliver(bus, [first, fourth, fifth], 13);
    await waitFor(() => expect(shown).toHaveLength(4));
    await deliver(bus, [first, fourth], 14);
    expect(shown[3].close).toHaveBeenCalled();
    act(() => {
      shown[3].onclick?.(new Event("click"));
    });
    expect(peekSupervisionRequest()).toBeNull();
    expect(focus).toHaveBeenCalledTimes(1);
  });

  it("keeps a refused alert visible instead of failing silently", async () => {
    installNotifications(
      "granted",
      "granted",
      new TypeError("Illegal constructor"),
    );
    const bus = queueHandler(page([first]));
    renderPanel();
    await enableAlerts();
    setBackground(true);
    await deliver(bus, [first, second], 9);
    expect(
      await screen.findByText(
        "This browser refused to show a desktop alert: Illegal constructor. New decisions still appear here.",
      ),
    ).toBeInTheDocument();
  });

  it("folds snapshots deterministically and bounds what it remembers", () => {
    const baseline = admitSnapshot(undefined, page([first]), false);
    expect(baseline.fresh).toEqual([]);
    expect([...baseline.seen]).toEqual([decisionKey(first)]);
    const next = admitSnapshot(baseline.seen, page([first, second]), false);
    expect(next.fresh.map((item) => item.question_id)).toEqual(["q2"]);
    expect(
      admitSnapshot(next.seen, page([first, second]), false).fresh,
    ).toEqual([]);
    const reasked = { ...second, asked_at_ms: 9_000 };
    expect(admitSnapshot(next.seen, page([reasked]), false).fresh).toHaveLength(
      1,
    );
    const many = new Set(
      Array.from({ length: SEEN_DECISIONS_LIMIT }, (_, index) => `k${index}`),
    );
    const bounded = admitSnapshot(many, page([second]), false).seen;
    expect(bounded.size).toBe(SEEN_DECISIONS_LIMIT);
    expect(bounded.has("k0")).toBe(false);
    expect(bounded.has(decisionKey(second))).toBe(true);
    expect(alertCopy([first, second, entry({ question_id: "q3" })])).toEqual({
      title: "Refact: 3 new decisions are waiting",
      body: "Open Attention to review. 1 approval included. Nothing is answered until you choose.",
    });
  });
});
