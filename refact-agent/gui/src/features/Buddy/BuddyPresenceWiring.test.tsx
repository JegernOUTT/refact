import {
  act,
  installNativeBuddyBus,
  nativeBuddyConfig,
  nativeBuddySnapshot,
  renderNativeBuddy,
} from "./__tests__/nativeBuddyBusFixture";
import { BuddyNativeApprovals } from "./BuddyNativeApprovals";
import { BuddyNativeDecisions } from "./BuddyNativeDecisions";
import { BuddyNativeWork } from "./BuddyNativeWork";
import { useBuddyAttention } from "./Companion/useBuddyAttention";
import { resetBuddyPersistentState } from "./ui";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "../../utils/test-utils";
import { BuddyCanvas } from "./BuddyCanvas";
import { BuddyWorld } from "./BuddyWorld";
import { BuddyPresenceProvider } from "./BuddyPresenceProvider";
import { useBuddyPresencePreferences } from "./buddyPresenceMotion";
import { createInitialSemanticState } from "./state";
import { setBuddyTextPresence } from "./useBuddyTextPresence";
import { PALETTES, STAGES } from "./constants";

const PROJECT_ROOT = "/fixture";

const project = {
  project_root: PROJECT_ROOT,
  coverage: "loaded_native_sessions",
};
const work = { ...project, next_cursor: null, sessions: [] };
const decisions = { ...project, questions: [] };
const presenceFrames = [
  nativeBuddySnapshot("buddy.work", work),
  nativeBuddySnapshot("buddy.decisions", decisions),
];

function AttentionProbe() {
  const { count } = useBuddyAttention(nativeBuddyConfig, PROJECT_ROOT);
  return <output data-testid="attention-probe">{count}</output>;
}

function setHidden(value: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value });
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => (value ? "hidden" : "visible"),
  });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("visibilitychange"));
  });
}

function stubReducedMotion(reduced: boolean) {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: reduced && query.includes("prefers-reduced-motion"),
    media: query,
    onchange: null,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    addListener: () => undefined,
    removeListener: () => undefined,
    dispatchEvent: () => false,
  }));
}

function captureFrames() {
  let id = 0;
  const frames = new Map<number, FrameRequestCallback>();
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    frames.set(++id, callback);
    return id;
  });
  vi.stubGlobal("cancelAnimationFrame", (handle: number) =>
    frames.delete(handle),
  );
  return frames;
}

function stepFrames(frames: Map<number, FrameRequestCallback>, at: number) {
  for (const [handle, callback] of [...frames.entries()]) {
    frames.delete(handle);
    act(() => callback(at));
  }
}

function PresenceProbe() {
  const presence = useBuddyPresencePreferences();
  return (
    <output
      data-testid="presence-probe"
      data-enabled={String(presence.enabled)}
      data-reduced-motion={String(presence.reducedMotion)}
    >
      {presence.workState}
    </output>
  );
}

const sceneProps = {
  state: createInitialSemanticState(),
  stage: STAGES[0],
  palette: PALETTES[0],
  pulse: null,
  pet: undefined,
  nowPlaying: null,
  activeQuest: null,
  activeSpeech: null,
  setupNeeded: false,
  onCanvasEvent: () => undefined,
  onCare: () => undefined,
  onOpenPage: () => undefined,
  onRunMode: () => undefined,
  onDismissSetup: () => undefined,
  onSpeechControl: () => undefined,
};

describe("BuddyPresenceProvider wiring", () => {
  beforeEach(() => {
    resetBuddyPersistentState();
    setHidden(false);
  });
  afterEach(() => {
    setHidden(false);
    setBuddyTextPresence(false);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("enables presence and derives a live work state from native facts", async () => {
    installNativeBuddyBus(presenceFrames);
    renderNativeBuddy(
      <BuddyPresenceProvider>
        <PresenceProbe />
      </BuddyPresenceProvider>,
    );

    const probe = screen.getByTestId("presence-probe");
    expect(probe).toHaveAttribute("data-enabled", "true");
    expect(probe).toHaveAttribute("data-reduced-motion", "undefined");
    await waitFor(() => expect(probe).toHaveTextContent("idle"));
  });

  it("makes zero Buddy HTTP requests during five idle minutes, including hide and resume", async () => {
    vi.useFakeTimers();
    const activeDecisions = {
      ...decisions,
      questions: [
        {
          project_root: PROJECT_ROOT,
          chat_id: "chat-a",
          question: {
            tool_call_id: "ask-1",
            asked_at_ms: 1,
            status: "pending",
            questions: [{ id: "continue", type: "yes_no", text: "Continue?" }],
          },
        },
      ],
    };
    const bus = installNativeBuddyBus(
      [
        nativeBuddySnapshot("buddy.work", work),
        nativeBuddySnapshot("buddy.decisions", activeDecisions),
        nativeBuddySnapshot("buddy.approvals", {
          ...project,
          engine_identity: "fixture-engine",
          warnings: [],
          sessions: [
            {
              chat_id: "chat-a",
              source_version: "a".repeat(64),
              browser_request_id: null,
              warnings: [],
              tools: [
                {
                  type: "confirmation",
                  tool_call_id: "tool-1",
                  tool_name: "shell",
                  command: "cat private",
                  rule: "Privacy approval required",
                },
              ],
            },
          ],
        }),
        nativeBuddySnapshot("buddy.attention", {
          ...project,
          engine_identity: "fixture-engine",
          partial: false,
          busy_chat_ids: [],
          rows: [
            {
              id: "attention-1",
              kind: "question",
              chat_id: "chat-a",
              reason: "User response required",
              effect: "Waiting for answer",
              actionable: true,
              source_version: null,
              literal_command: null,
              display_command: null,
              cwd: null,
              tool_call_id: "ask-1",
              parent_chat_id: null,
              expires_at: null,
              run_generation: null,
              question: null,
            },
          ],
        }),
      ],
      { heartbeat: true },
    );
    renderNativeBuddy(
      <BuddyPresenceProvider>
        <PresenceProbe />
        <AttentionProbe />
        <BuddyNativeApprovals />
        <BuddyNativeDecisions />
        <BuddyNativeWork />
      </BuddyPresenceProvider>,
    );
    fireEvent.click(screen.getByRole("button", { name: /Background work/ }));
    await vi.waitFor(() => {
      expect(screen.getByTestId("presence-probe")).toHaveTextContent(
        "awaiting_decision",
      );
      expect(screen.getByRole("radio", { name: "Yes" })).toBeEnabled();
      expect(
        screen.getByRole("radio", { name: "Accept this request" }),
      ).toBeEnabled();
      expect(screen.getByTestId("attention-probe")).toHaveTextContent("1");
      expect(
        screen.getByText("No background work in open chats."),
      ).toBeTruthy();
    });
    const subscriptions = bus.controls.flatMap(
      ({ replace }) => replace?.map(({ topic }) => topic) ?? [],
    );
    expect(subscriptions).toEqual(
      expect.arrayContaining([
        "buddy.approvals",
        "buddy.attention",
        "buddy.decisions",
        "buddy.work",
      ]),
    );
    const controlCount = bus.controls.length;
    expect(bus.buddyRequests).toEqual([]);
    await act(async () => vi.advanceTimersByTimeAsync(150_000));
    setHidden(true);
    await act(async () => vi.advanceTimersByTimeAsync(150_000));
    setHidden(false);
    await act(async () => vi.advanceTimersByTimeAsync(100));
    expect(bus.buddyRequests).toEqual([]);
    expect(bus.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(controlCount);
    expect(screen.getByTestId("presence-probe")).toHaveTextContent(
      "awaiting_decision",
    );
    expect(screen.getByTestId("attention-probe")).toHaveTextContent("1");
  });

  it.each(["avatar", "scene"] as const)(
    "keeps no queued animation frame while the %s is hidden",
    (surface) => {
      const frames = captureFrames();
      vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);

      const view = render(
        <BuddyPresenceProvider>
          <PresenceProbe />
          {surface === "avatar" ? (
            <BuddyCanvas state={createInitialSemanticState()} />
          ) : (
            <BuddyWorld {...sceneProps} />
          )}
        </BuddyPresenceProvider>,
      );

      expect(screen.getByTestId("presence-probe")).toHaveAttribute(
        "data-enabled",
        "true",
      );
      expect(frames.size).toBeGreaterThan(0);
      setHidden(true);
      expect(frames.size).toBe(0);
      setHidden(false);
      expect(frames.size).toBeGreaterThan(0);
      view.unmount();
      expect(frames.size).toBe(0);
    },
  );

  it("throttles drawn frames under prefers-reduced-motion", () => {
    stubReducedMotion(true);
    const frames = captureFrames();
    const getContext = vi
      .spyOn(HTMLCanvasElement.prototype, "getContext")
      .mockReturnValue(null);

    render(
      <BuddyPresenceProvider>
        <BuddyCanvas state={createInitialSemanticState()} />
      </BuddyPresenceProvider>,
    );

    for (const at of [0, 100, 200, 300]) stepFrames(frames, at);
    expect(getContext).toHaveBeenCalledTimes(2);
  });

  it("draws every frame when reduced motion is not requested", () => {
    stubReducedMotion(false);
    const frames = captureFrames();
    const getContext = vi
      .spyOn(HTMLCanvasElement.prototype, "getContext")
      .mockReturnValue(null);

    render(
      <BuddyPresenceProvider>
        <BuddyCanvas state={createInitialSemanticState()} />
      </BuddyPresenceProvider>,
    );

    for (const at of [0, 100, 200, 300]) stepFrames(frames, at);
    expect(getContext).toHaveBeenCalledTimes(4);
  });

  it("offers pause and stop controls for a started play session", () => {
    render(
      <BuddyPresenceProvider>
        <BuddyWorld {...sceneProps} />
      </BuddyPresenceProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: /^Play fetch with/ }));

    expect(
      screen.getByRole("button", { name: "Pause play" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Stop play" }),
    ).toBeInTheDocument();
  });

  it("suspends a running play session when the document is hidden", () => {
    render(
      <BuddyPresenceProvider>
        <BuddyWorld {...sceneProps} />
      </BuddyPresenceProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: /^Play fetch with/ }));
    expect(screen.getByTestId("buddy-world")).toHaveAttribute(
      "data-play-suspended",
      "false",
    );

    setHidden(true);

    expect(screen.getByTestId("buddy-world")).toHaveAttribute(
      "data-play-suspended",
      "true",
    );
    expect(
      screen.getByRole("button", { name: "Resume play" }),
    ).toBeInTheDocument();
  });

  it("propagates the text-only presence preference to the scene", () => {
    setBuddyTextPresence(true);

    render(
      <BuddyPresenceProvider>
        <BuddyWorld {...sceneProps} />
      </BuddyPresenceProvider>,
    );

    expect(screen.getByTestId("buddy-world").className).toMatch(/textScene/);
    expect(screen.queryByTestId("buddy-sprite-hit")).toBeNull();
  });

  it("draws the scene character when text-only presence is off", () => {
    setBuddyTextPresence(false);

    render(
      <BuddyPresenceProvider>
        <BuddyWorld {...sceneProps} />
      </BuddyPresenceProvider>,
    );

    expect(screen.getByTestId("buddy-world").className).not.toMatch(
      /textScene/,
    );
    expect(screen.getByTestId("buddy-sprite-hit")).toBeInTheDocument();
  });

  it("leaves a play session unstoppable without the provider", () => {
    render(<BuddyWorld {...sceneProps} />);

    fireEvent.click(screen.getByRole("button", { name: /^Play fetch with/ }));

    expect(screen.queryByRole("button", { name: "Pause play" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Stop play" })).toBeNull();
  });
});
