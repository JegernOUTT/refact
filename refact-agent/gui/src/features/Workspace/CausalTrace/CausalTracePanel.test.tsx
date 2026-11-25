import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { screen, fireEvent } from "../../../utils/test-utils";
import { encodeVariant } from "../../../services/refact/eventBus/variant";
import {
  coordinationBusFixture,
  renderOnBus,
} from "../WorkPanel/coordinationBusTestFixture";
import { CausalTracePanel } from "./CausalTracePanel";
import { causalPageFixture } from "../../../services/refact/causalFixtures";
import type {
  CausalEvent,
  CausalPage,
} from "../../../services/refact/causalTypes";

const renderPanel = (chatId?: string) =>
  renderOnBus(<CausalTracePanel chatId={chatId} />);

function traceHandler(
  page: Record<string, unknown> | CausalPage,
  root = "decision:d",
) {
  return coordinationBusFixture([
    {
      topic: "work.causal",
      variant: encodeVariant("work-trace", { root }),
      payload: page,
    },
  ]);
}

function selectRoot(root: string) {
  fireEvent.change(screen.getByLabelText("Root event id"), {
    target: { value: root },
  });
  fireEvent.click(screen.getByRole("button", { name: "Trace" }));
}

function trace(root = "decision:d") {
  renderPanel();
  selectRoot(root);
}

const event = (index: number): CausalEvent => ({
  event_id: `event:${index}`,
  seq: index,
  kind: "delivery",
  scope: "chat",
  work: { runtime: "trajectory", id: "chat" },
  causes: [{ event: `event:${index - 1}` }],
  recorded_at_ms: 1_000 + index,
});

describe("Causal trace panel", () => {
  it("asks for a root before claiming anything about causality", async () => {
    renderPanel();
    expect(await screen.findByText("No event selected")).toBeInTheDocument();
    expect(screen.queryByLabelText("Replay of recorded decisions")).toBeNull();
  });

  it("renders an explicit unavailable state rather than an empty success", async () => {
    coordinationBusFixture([
      {
        topic: "work.causal",
        variant: encodeVariant("work-trace", { root: "decision:d" }),
        type: "unavailable",
        payload: { code: "unavailable" },
      },
    ]);
    trace();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Trace unavailable",
    );
    expect(screen.queryByText(/replayed identically/)).toBeNull();
  });

  it("renders a recorded event with nothing left to trace as a gap, not as nothing happening", async () => {
    traceHandler({
      ...causalPageFixture,
      events: [],
      total: 0,
      returned: 0,
      gaps: ["decision:d"],
      gap_count: 1,
      complete: false,
    });
    trace();
    expect(
      await screen.findByText("Nothing recorded for this event"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/not proof that nothing happened/),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Trace completeness")).toHaveTextContent(
      "This trace is incomplete",
    );
  });

  it("renders one event and its resolved and unknown edges", async () => {
    traceHandler(causalPageFixture);
    trace();
    expect(await screen.findByText("decision:d")).toBeInTheDocument();
    expect(screen.getByLabelText("Causes of decision:d")).toHaveTextContent(
      "caused by evidence:f",
    );
    expect(screen.getByLabelText("Causes of evidence:f")).toHaveTextContent(
      "the producer did not record what caused this",
    );
    expect(screen.getByText("Evidence")).toBeInTheDocument();
  });

  it("shows a cause the trace does not carry as a gap instead of an edge", async () => {
    traceHandler({
      ...causalPageFixture,
      events: [causalPageFixture.events[0]],
      total: 1,
      returned: 1,
      gaps: ["evidence:f"],
      gap_count: 1,
      complete: false,
    });
    trace();
    expect(
      await screen.findByText("Gap: evidence:f is not in this trace"),
    ).toBeInTheDocument();
    expect(screen.queryByText("caused by evidence:f")).toBeNull();
    expect(screen.getByLabelText("Trace completeness")).toHaveTextContent(
      "1 cause could not be resolved",
    );
  });

  it("names an absent durable ledger as a reason the trace is incomplete", async () => {
    traceHandler({
      ...causalPageFixture,
      durable: false,
      gaps: [],
      gap_count: 0,
      complete: false,
    });
    trace();
    expect(
      await screen.findByLabelText("Trace completeness"),
    ).toHaveTextContent("the durable ledger could not be read");
  });

  it("never claims a complete trace while gaps are reported", async () => {
    traceHandler({ ...causalPageFixture, complete: true });
    trace();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Trace unavailable",
    );
  });

  it("pages a large trace instead of rendering every node", async () => {
    const page: CausalPage = {
      ...causalPageFixture,
      root: "event:10000",
      events: Array.from({ length: 50 }, (_, index) => event(10_000 - index)),
      total: 10_000,
      returned: 50,
      truncated: true,
      next_cursor: "w1.next",
      gaps: [],
      gap_count: 0,
      complete: true,
      replay: { ...causalPageFixture.replay, steps: 10_000 },
    };
    traceHandler(page, "event:10000");
    trace("event:10000");
    expect(await screen.findByText("event:10000")).toBeInTheDocument();
    expect(screen.getAllByText(/^event:\d+$/)).toHaveLength(50);
    expect(screen.getByText(/10000 recorded steps/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Next page" })).toBeEnabled();
  });

  it("reports a replay divergence with the diverging step named", async () => {
    traceHandler({
      ...causalPageFixture,
      replay: {
        ...causalPageFixture.replay,
        steps: 2,
        finding_count: 1,
        findings: [
          {
            step: "spawn:child",
            scope: "child",
            divergence: {
              kind: "cause_not_yet_admitted",
              cause: "decision:d",
            },
          },
        ],
      },
    });
    trace();
    expect(
      await screen.findByLabelText("Replay divergences"),
    ).toHaveTextContent("spawn:child");
    expect(
      screen.getByText(/Cause decision:d had not been admitted/),
    ).toBeInTheDocument();
    expect(screen.getByText("1 divergence")).toBeInTheDocument();
  });

  it("states that replay does not reproduce model output and claims nothing more", async () => {
    traceHandler(causalPageFixture);
    trace();
    const replay = await screen.findByLabelText("Replay of recorded decisions");
    expect(replay).toHaveTextContent("does not re-run any model");
    expect(replay).toHaveTextContent("does not reproduce model output");
    expect(replay).toHaveTextContent(
      "2 recorded coordination steps replayed identically.",
    );
    const copy = replay.textContent ?? "";
    for (const claim of [
      /\breproduces model output/,
      /\breproduces the model/,
      /same tokens\b/,
      /identical model output/,
      /replays the model\b/,
    ]) {
      expect(copy).not.toMatch(claim);
    }
    expect(copy).toMatch(/coordination decisions only/);
  });

  it("selects a chat-scoped root, clears on denial, and ignores pushed events for an old root", async () => {
    const chatId = "chat-a";
    const old = encodeVariant("work-trace", { root: "old" });
    const next = encodeVariant("work-trace", { root: "new" });
    const oldPage = {
      ...causalPageFixture,
      root: "old",
      events: [event(1)],
      returned: 1,
    };
    const newPage = {
      ...causalPageFixture,
      root: "new",
      events: [event(2)],
      returned: 1,
    };
    const bus = coordinationBusFixture([
      { topic: "work.causal", chatId, variant: old, payload: oldPage },
      { topic: "work.causal", chatId, variant: next, payload: newPage },
    ]);
    renderPanel(chatId);
    selectRoot("old");
    expect(await screen.findByText("event:1")).toBeInTheDocument();
    await act(async () => {
      bus.topicError("work.causal", "revoked", old, chatId);
      await Promise.resolve();
    });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Access is denied",
    );
    expect(screen.queryByText("event:1")).not.toBeInTheDocument();
    selectRoot("new");
    expect(await screen.findByText("event:2")).toBeInTheDocument();
    await act(async () => {
      bus.push({
        topic: "work.causal",
        chatId,
        variant: old,
        payload: oldPage,
      });
      await Promise.resolve();
    });
    expect(screen.queryByText("event:1")).not.toBeInTheDocument();
    expect(
      bus.controls.flatMap((control) => control.replace ?? []),
    ).toContainEqual(
      expect.objectContaining({
        topic: "work.causal",
        scope: expect.objectContaining({
          chat_id: chatId,
          variant: next,
        }) as unknown,
      }),
    );
  });
});
