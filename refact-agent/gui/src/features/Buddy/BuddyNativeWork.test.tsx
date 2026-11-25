import { beforeEach, describe, it, expect } from "vitest";
import { screen, fireEvent, waitFor } from "../../utils/test-utils";
import {
  act,
  installNativeBuddyBus,
  nativeBuddySnapshot,
  renderNativeBuddy,
} from "./__tests__/nativeBuddyBusFixture";
import { BuddyNativeWork } from "./BuddyNativeWork";
import { resetBuddyPersistentState } from "./ui";
import { parseNativeWork } from "../../services/refact/buddyNativeWork";

const session = {
  chat_id: "native",
  title: "Provider reliability",
  model: "chosen/model",
  state: "paused",
  persistence_pending: true,
  agents: [
    {
      agent_id: "child",
      title: "Provider check",
      status: "completed",
      model: "chosen/model",
      progress: null,
    },
  ],
  agents_truncated: false,
  pending_questions: 1,
  approval_count: 2,
  browser_decision_pending: false,
  error: null,
  goal: {
    version: 1,
    content: "Keep the selected model",
    active: true,
    status: "paused",
    turns_used: 2,
    tokens_used: 300,
    max_turns: null,
    max_tokens: null,
    latest_verdict: null,
    gaps: [],
    verification_blocked: true,
    truncated: false,
  },
};
const snapshot = {
  schema_version: 1,
  project_root: "/scratch",
  coverage: "loaded_native_sessions",
  next_cursor: null,
  sessions: [session],
};
const workFrame = (body = snapshot, revision?: number) =>
  nativeBuddySnapshot("buddy.work", body, revision);

describe("Native work status", () => {
  beforeEach(() => resetBuddyPersistentState());

  it("loads on demand and keeps worker completion separate from goal verification", async () => {
    const bus = installNativeBuddyBus([workFrame()]);
    renderNativeBuddy(<BuddyNativeWork />);
    await waitFor(() => expect(bus.controls[0]?.replace).toEqual([]));
    const trigger = screen.getByRole("button", { name: /Background work/ });
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(trigger);
    expect(trigger).toHaveAttribute("aria-expanded", "true");
    expect(await screen.findByText("Provider reliability")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Goal and workers/ }));
    expect(screen.queryByText("native")).toBeNull();
    expect(screen.getByText("Paused")).toBeTruthy();
    expect(screen.getAllByText("model").length).toBeGreaterThan(0);
    expect(screen.getByText("Keep the selected model")).toBeTruthy();
    expect(
      screen.getByText(/Worker completion is not verification/),
    ).toBeTruthy();
    expect(screen.getByText(/awaiting persistence/)).toBeTruthy();
    expect(screen.getByText(/2 tool or privacy approvals/)).toBeTruthy();
    expect(screen.getByText(/Verification is blocked/)).toBeTruthy();
    expect(bus.controls.at(-1)?.replace?.map(({ topic }) => topic)).toEqual([
      "buddy.work",
    ]);
    fireEvent.click(trigger);
    await waitFor(() => expect(bus.controls.at(-1)?.replace).toEqual([]));
    expect(bus.buddyRequests).toEqual([]);
  });

  it("resumes the cursor on reconnect and resets the topic when the stream has a gap", async () => {
    const bus = installNativeBuddyBus([workFrame()]);
    const view = renderNativeBuddy(<BuddyNativeWork />);
    fireEvent.click(screen.getByRole("button", { name: /Background work/ }));
    await screen.findByText("Provider reliability");
    expect(bus.requests).toHaveLength(1);
    act(() => bus.close());
    await waitFor(() => {
      expect(view.store.getState().eventBus.status).toBe("reconnecting");
      expect(screen.getByText("Provider reliability")).toBeVisible();
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });
    await waitFor(() =>
      expect(bus.controls.at(-1)).toMatchObject({
        connection_id: "connection-2",
        replace: [
          expect.objectContaining({
            topic: "buddy.work",
            cursor: { epoch: "epoch-test", seq: "0" },
          }),
        ],
      }),
    );
    await waitFor(() =>
      expect(view.store.getState().eventBus.status).toBe("connected"),
    );
    const recovered = {
      ...workFrame(
        { ...snapshot, sessions: [{ ...session, title: "Recovered work" }] },
        2,
      ),
      epoch: "new-worker-epoch",
    };
    bus.setSnapshot(recovered);
    await bus.push({
      topic: "buddy.work",
      type: "delta",
      epoch: recovered.epoch,
      payload: recovered.payload,
    });
    expect(await screen.findByText("Recovered work")).toBeTruthy();
    expect(screen.queryByText("Provider reliability")).toBeNull();
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.work",
    ]);
    expect(bus.requests).toHaveLength(2);
    expect(bus.buddyRequests).toEqual([]);
  });

  it("shows a terminal connection failure without offering a topic retry", async () => {
    const bus = installNativeBuddyBus([workFrame()]);
    const view = renderNativeBuddy(<BuddyNativeWork />);
    fireEvent.click(screen.getByRole("button", { name: /Background work/ }));
    await screen.findByText("Provider reliability");

    act(() => {
      bus.send({
        v: 1,
        topic: "_bus",
        type: "closing",
        payload: { code: "revoked" },
      });
    });

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn't load background work.",
    );
    expect(view.store.getState().eventBus.status).toBe("failed");
    expect(screen.queryByText("Provider reliability")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    expect(
      screen.getByRole("button", { name: "Refresh background work" }),
    ).toBeDisabled();
    expect(bus.requests).toHaveLength(1);
    expect(bus.buddyRequests).toEqual([]);
  });

  it("rejects unsupported states, unsafe counts and duplicate native identities", () => {
    expect(parseNativeWork(snapshot).sessions[0].goal?.status).toBe("paused");
    for (const value of [
      { ...snapshot, schema_version: 2 },
      { ...snapshot, sessions: [session, session] },
      { ...snapshot, sessions: [{ ...session, state: "made_up" }] },
      { ...snapshot, sessions: [{ ...session, pending_questions: -1 }] },
      {
        ...snapshot,
        sessions: [
          {
            ...session,
            goal: { ...session.goal, tokens_used: Number.MAX_SAFE_INTEGER + 1 },
          },
        ],
      },
    ])
      expect(() => parseNativeWork(value)).toThrow();
  });
});
