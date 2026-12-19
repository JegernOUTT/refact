import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import userEvent from "@testing-library/user-event";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { workFixture } from "../../../services/refact/workFixtures";
import { causalPageFixture } from "../../../services/refact/causalFixtures";
import { stopEventBus } from "../../../services/refact/eventBus/store";
import { encodeVariant } from "../../../services/refact/eventBus/variant";
import type {
  AttentionEntry,
  AttentionQueue,
} from "../../../services/refact/attentionTypes";
import { cancelPromptReveal } from "../AttentionPanel/attentionRouting";
import { AgentWorkSection } from "./AgentWorkSection";
import {
  openSupervision,
  peekSupervisionRequest,
  resetSupervisionRequests,
} from "./supervisionNavigation";
import {
  coordinationBusFixture,
  renderOnBus,
} from "./coordinationBusTestFixture";

let usesTooltipClock = false;
let stopBus: (() => void) | undefined;

function tooltipUser() {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout"],
    shouldAdvanceTime: true,
  });
  usesTooltipClock = true;
  return userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
}

afterEach(async () => {
  try {
    cancelPromptReveal();
    resetSupervisionRequests();
    if (usesTooltipClock) {
      stopBus?.();
      cleanup();
      for (let pass = 0; pass < 3 && vi.getTimerCount() > 0; pass += 1) {
        await act(async () => {
          await vi.runOnlyPendingTimersAsync();
        });
      }
      expect(vi.getTimerCount()).toBe(0);
    }
  } finally {
    if (usesTooltipClock) vi.useRealTimers();
    usesTooltipClock = false;
    stopBus = undefined;
    vi.restoreAllMocks();
  }
});

const entry = (overrides: Partial<AttentionEntry> = {}): AttentionEntry => ({
  question_id: "ship",
  text: "Ship it?",
  kind: "user_input",
  priority: "normal",
  state: "waiting",
  rank: 1,
  rank_reason: "1 run blocked · normal priority",
  blocked_runs: 1,
  waiters: ["chat-a:call-1"],
  asked_by: "chat-a:call-1",
  merged_waiters: [],
  presented: true,
  irreversible: false,
  project: "/project",
  asked_at_ms: 1_000,
  deliveries: [
    {
      chat_id: "chat-a",
      tool_call_id: "call-1",
      question_id: "ship",
      asked_at_ms: 1_000,
    },
  ],
  ...overrides,
});

const queue = (waiting: AttentionEntry[]): AttentionQueue => ({
  waiting,
  settled: [],
  outstanding: waiting.length,
  cap: 8,
  batch_window_ms: 1_000,
  default_timeout_secs: 60,
  silent_defaults: 0,
  generated_at_ms: 2_000,
});

const subscribedTopics = (bus: ReturnType<typeof coordinationBusFixture>) =>
  bus.controls
    .flatMap((control) => control.replace ?? [])
    .map((key) => key.topic);

describe("Agent work section", () => {
  it("keeps project-work selections on the generic callback", async () => {
    const user = tooltipUser();
    coordinationBusFixture([
      {
        topic: "work.overview",
        payload: {
          ...workFixture,
          rows: [{ ...workFixture.rows[0], chat_id: "project-chat" }],
        },
      },
    ]);
    const onNavigate = vi.fn();
    const onAgentNavigate = vi.fn();
    const view = renderOnBus(
      <AgentWorkSection
        chatId={null}
        onNavigate={onNavigate}
        onAgentNavigate={onAgentNavigate}
      />,
    );
    stopBus = () => view.store.dispatch(stopEventBus());
    await user.click(screen.getByRole("button", { name: "Project work" }));
    await user.click(
      await screen.findByRole("button", { name: "Open trajectory" }),
    );
    expect(onNavigate).toHaveBeenCalledWith("project-chat");
    expect(onAgentNavigate).not.toHaveBeenCalled();
  });

  it("keeps Attention out of the overflow menu, selects overflow views by keyboard and retains the current view label", async () => {
    const user = tooltipUser();
    render(<AgentWorkSection chatId={null} />);
    const nav = screen.getByRole("group", { name: "Agent work scope" });
    const more = within(nav).getByRole("button", { name: "More views" });
    more.focus();
    await user.keyboard("{Enter}");
    const causality = await screen.findByRole("menuitemradio", {
      name: "Causality",
    });
    expect(
      screen.getAllByRole("menuitemradio").map((item) => item.textContent),
    ).toEqual(["Causality", "Hooks", "Metrics"]);
    await waitFor(() => expect(causality).toHaveFocus());
    await user.keyboard("{Enter}");
    expect(await screen.findByText("No event selected")).toBeInTheDocument();
    expect(within(nav).getByText("Causality")).toBeInTheDocument();
    expect(more).toHaveAttribute("data-selected", "true");
    await waitFor(() => expect(more).toHaveFocus());
    await user.keyboard("{Enter}");
    expect(
      await screen.findByRole("menuitemradio", { name: "Causality" }),
    ).toHaveAttribute("aria-checked", "true");
    await user.keyboard("{Escape}");
    await waitFor(() => expect(more).toHaveFocus());
  });

  it("keeps every exact dock label keyboard reachable and mounts only the selected view beside the waiting count", async () => {
    const user = tooltipUser();
    const bus = coordinationBusFixture([
      {
        topic: "work.overview",
        type: "unavailable",
        payload: { code: "unavailable" },
      },
      {
        topic: "attention",
        type: "unavailable",
        payload: { code: "unavailable" },
      },
      {
        topic: "metrics.overview",
        type: "unavailable",
        payload: { code: "unavailable" },
      },
    ]);
    const view = renderOnBus(<AgentWorkSection chatId={null} />);
    stopBus = () => view.store.dispatch(stopEventBus());
    const nav = screen.getByRole("group", { name: "Agent work scope" });
    const labels = [
      "This chat",
      "Project work",
      "Attention",
      "Causality",
      "Hooks",
      "Metrics",
    ] as const;
    expect(
      within(nav)
        .getAllByRole("button")
        .map((button) => button.getAttribute("aria-label"))
        .filter((label) => label !== "More views"),
    ).toEqual(labels);
    // Only the waiting count is live before any view is opened.
    await waitFor(() => expect(subscribedTopics(bus)).toEqual(["attention"]));
    const attention = within(nav).getByRole("button", { name: "Attention" });
    await waitFor(() =>
      expect(attention).toHaveAccessibleDescription(
        "Waiting count unavailable",
      ),
    );
    within(nav).getByRole("button", { name: "This chat" }).focus();
    for (const label of labels.slice(1)) {
      await user.tab();
      expect(within(nav).getByRole("button", { name: label })).toHaveFocus();
      await user.keyboard("{Enter}");
      expect(within(nav).getByRole("button", { name: label })).toHaveAttribute(
        "aria-pressed",
        "true",
      );
      if (label === "Causality") {
        expect(
          await screen.findByText("No event selected"),
        ).toBeInTheDocument();
      } else {
        if (label === "Hooks") {
          await waitFor(() =>
            expect(subscribedTopics(bus)).toContain("catalog.hooks"),
          );
          act(() => bus.topicError("catalog.hooks", "unauthorized"));
        }
        const title = {
          "Project work": "Work unavailable",
          Attention: "Attention queue unavailable",
          Hooks: "Hooks unavailable",
          Metrics: "Metrics unavailable",
          "This chat": "",
        }[label];
        await waitFor(() =>
          expect(screen.getByRole("alert")).toHaveTextContent(title),
        );
      }
    }
    // Every interest set keeps the waiting count and at most the one view
    // that is open; each view subscribed only when it was selected.
    const sets = bus.controls.map((control) =>
      (control.replace ?? []).map((key) => key.topic),
    );
    for (const topics of sets) {
      expect(topics).toContain("attention");
      expect(topics.length).toBeLessThanOrEqual(2);
    }
    expect(
      sets.flatMap((topics) => topics.filter((topic) => topic !== "attention")),
    ).toEqual(["work.overview", "catalog.hooks", "metrics.overview"]);
    expect(
      screen.queryByRole("region", { name: "Project work" }),
    ).not.toBeInTheDocument();
  });

  it("shows Attention as a primary view with its live waiting count", async () => {
    coordinationBusFixture([
      {
        topic: "attention",
        payload: queue([
          entry(),
          entry({ question_id: "two", text: "Two?", rank: 2 }),
        ]),
      },
    ]);
    renderOnBus(<AgentWorkSection chatId={null} />);
    const nav = screen.getByRole("group", { name: "Agent work scope" });
    const attention = within(nav).getByRole("button", { name: "Attention" });
    await waitFor(() =>
      expect(attention).toHaveAccessibleDescription("2 waiting"),
    );
    expect(attention).toHaveTextContent("Attention2 waiting");
    expect(attention).toHaveAttribute("aria-pressed", "false");
  });

  it("applies a supervision request made before it mounted, once", async () => {
    coordinationBusFixture([
      {
        topic: "work.causal",
        chatId: "chat-a",
        variant: encodeVariant("work-trace", { root: "decision:d" }),
        payload: causalPageFixture,
      },
    ]);
    openSupervision("causal", "decision:d");
    const view = renderOnBus(<AgentWorkSection chatId="chat-a" />);
    const nav = screen.getByRole("group", { name: "Agent work scope" });
    expect(
      within(nav).getByRole("button", { name: "Causality" }),
    ).toHaveAttribute("aria-pressed", "true");
    expect(await screen.findByText("Decision made")).toBeInTheDocument();
    expect(screen.getByText(/^Tracing/)).toHaveTextContent(
      "Tracing decision:d",
    );
    expect(peekSupervisionRequest()).toBeNull();
    view.unmount();
    renderOnBus(<AgentWorkSection chatId="chat-a" />);
    expect(
      within(screen.getByRole("group", { name: "Agent work scope" })).getByRole(
        "button",
        { name: "This chat" },
      ),
    ).toHaveAttribute("aria-pressed", "true");
  });

  it("switches to Attention while mounted, focuses the requested question and opens its chat through the dock link", async () => {
    coordinationBusFixture([{ topic: "attention", payload: queue([entry()]) }]);
    const onNavigate = vi.fn();
    renderOnBus(<AgentWorkSection chatId={null} onNavigate={onNavigate} />);
    act(() => openSupervision("attention", "ship"));
    const item = await screen.findByRole("listitem", { name: "Ship it?" });
    expect(item).toHaveAttribute("aria-current", "true");
    fireEvent.click(
      within(item).getByRole("button", {
        name: "Open question in chat chat-a",
      }),
    );
    expect(onNavigate).toHaveBeenCalledWith("chat-a");
  });
});
