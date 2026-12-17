import { useRef } from "react";
import { act } from "react-dom/test-utils";
import { fireEvent, render, screen } from "../../utils/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { BuddyCanvas } from "./BuddyCanvas";
import { BuddyDreamCanvas } from "./BuddyDreamCanvas";
import { BuddyPresenceProvider } from "./BuddyPresenceProvider";
import { BuddyWorld } from "./BuddyWorld";
import {
  BuddyPresencePreviewContext,
  buddyPresenceMotion,
  useBuddyPresencePreferences,
  type BuddyWorkState,
} from "./buddyPresenceMotion";
import { useBuddyPlaySession } from "./hooks/useBuddyPlaySession";
import { REQUEST_COOLDOWN_MS } from "./buddyPlaySessions";
import { createBuddySpeechMemory } from "./buddySpeech";
import type { BuddyPetState } from "./types";
import { createInitialSemanticState } from "./state";
import { PALETTES, STAGES } from "./constants";

function hidden(value: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}
function HookHarness({
  pet,
  offerBusy = true,
}: {
  pet?: BuddyPetState;
  offerBusy?: boolean;
}) {
  const memory = useRef(createBuddySpeechMemory());
  const play = useBuddyPlaySession({
    name: "Pixel",
    pet,
    busy: false,
    offerBusy,
    buddyX: 50,
    directorIntentKind: null,
    directorIntentStartedAtMs: 0,
    speechMemory: memory.current,
  });
  return (
    <>
      <button onClick={play.startFetch}>Fetch</button>
      <button onClick={() => play.handleSceneClick(36, 78)}>Aim</button>
      <button onClick={play.resumePlay}>Resume</button>
      {play.requestPrompt?.controls.map((control) => (
        <button
          key={control.id}
          onClick={() => play.handleLocalControl(control)}
        >
          {control.label}
        </button>
      ))}
      <output>
        {play.session?.phase ?? play.suspension?.reason ?? "none"}
      </output>
    </>
  );
}
const value = (enabled = true, workState: BuddyWorkState = "idle") => ({
  enabled,
  workState,
  lowPower: false,
  textOnly: false,
  reducedMotion: undefined,
});

function PresenceLabel() {
  const presence = useBuddyPresencePreferences();
  return <output>{buddyPresenceMotion(presence.workState).label}</output>;
}

describe("mounted presence integrations", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(100000);
    hidden(false);
  });
  afterEach(() => {
    hidden(false);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });
  it("offers immediately on eligibility and retries only at the visible cooldown deadline", async () => {
    vi.setSystemTime(3 * REQUEST_COOLDOWN_MS);
    const pet: BuddyPetState = {
      needs: {
        hunger: 0,
        energy: 100,
        hygiene: 100,
        boredom: 80,
        affection: 50,
      },
      condition: {
        sleeping: false,
        hungry: false,
        sleepy: false,
        dirty: false,
        bored: true,
        lonely: false,
      },
      evolution: {
        care_score: 0,
        neglect_score: 0,
        open_seconds: 0,
        last_evolved_at: null,
      },
    };
    const tree = (offerBusy: boolean) => (
      <BuddyPresencePreviewContext.Provider value={value()}>
        <HookHarness pet={pet} offerBusy={offerBusy} />
      </BuddyPresencePreviewContext.Provider>
    );
    const view = render(tree(true));
    expect(screen.queryByRole("button", { name: "Later" })).toBeNull();
    view.rerender(tree(false));
    fireEvent.click(screen.getByRole("button", { name: "Later" }));
    expect(screen.queryByRole("button", { name: "Later" })).toBeNull();
    hidden(true);
    await act(async () => vi.advanceTimersByTimeAsync(REQUEST_COOLDOWN_MS));
    expect(screen.queryByRole("button", { name: "Later" })).toBeNull();
    hidden(false);
    expect(screen.getByRole("button", { name: "Later" })).toBeInTheDocument();
  });
  it("does not describe unavailable provider facts as idle", () => {
    render(
      <BuddyPresenceProvider>
        <PresenceLabel />
      </BuddyPresenceProvider>,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Current work presence unavailable; no execution is inferred.",
    );
    expect(screen.queryByText("Idle and available.")).not.toBeInTheDocument();
  });

  it("cancels dream frames on hide, surface collapse and unmount without restarting stale callbacks", () => {
    let id = 0;
    const frames = new Map<number, FrameRequestCallback>();
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
      frames.set(++id, callback);
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (handle: number) =>
      frames.delete(handle),
    );
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(
      {} as CanvasRenderingContext2D,
    );
    const view = render(<BuddyDreamCanvas kind="sky_flight" />);
    expect(frames.size).toBe(1);
    const staleFrame = [...frames.values()][0];
    hidden(true);
    expect(frames.size).toBe(0);
    staleFrame(100);
    expect(frames.size).toBe(0);
    hidden(false);
    expect(frames.size).toBe(1);
    view.rerender(<BuddyDreamCanvas kind="sky_flight" visible={false} />);
    expect(frames.size).toBe(0);
    view.rerender(<BuddyDreamCanvas kind="sky_flight" />);
    expect(frames.size).toBe(1);
    const unmountedFrame = [...frames.values()][0];
    view.unmount();
    expect(frames.size).toBe(0);
    unmountedFrame(200);
    expect(frames.size).toBe(0);
    hidden(true);
    const hiddenView = render(<BuddyDreamCanvas kind="sky_flight" />);
    expect(frames.size).toBe(0);
    hiddenView.unmount();
  });
  it("freezes the actual live play hook clock on hide and work interruption", () => {
    const view = render(
      <BuddyPresencePreviewContext.Provider value={value()}>
        <HookHarness />
      </BuddyPresencePreviewContext.Provider>,
    );
    fireEvent.click(screen.getByText("Fetch"));
    fireEvent.click(screen.getByText("Aim"));
    act(() => {
      vi.advanceTimersByTime(200);
    });
    hidden(true);
    expect(screen.getByRole("status")).toHaveTextContent("hidden");
    act(() => {
      vi.advanceTimersByTime(60000);
    });
    hidden(false);
    fireEvent.click(screen.getByText("Resume"));
    act(() => {
      vi.advanceTimersByTime(749);
    });
    expect(screen.getByRole("status")).toHaveTextContent("throwing");
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.getByRole("status")).toHaveTextContent("chasing");
    view.rerender(
      <BuddyPresencePreviewContext.Provider
        value={value(true, "awaiting_decision")}
      >
        <HookHarness />
      </BuddyPresencePreviewContext.Provider>,
    );
    expect(screen.getByRole("status")).toHaveTextContent("work_took_over");
    fireEvent.click(screen.getByText("Resume"));
    expect(screen.getByRole("status")).toHaveTextContent("work_took_over");
    view.unmount();
    expect(vi.getTimerCount()).toBe(0);
  });
  it("preserves default-off live play behavior", () => {
    render(<HookHarness />);
    fireEvent.click(screen.getByText("Fetch"));
    fireEvent.click(screen.getByText("Aim"));
    hidden(true);
    act(() => {
      vi.advanceTimersByTime(950);
    });
    expect(screen.getByRole("status")).toHaveTextContent("chasing");
  });
  it.each(["avatar", "world"])(
    "owns zero queued animation frames when %s is hidden or unmounted",
    (kind) => {
      let id = 0;
      const frames = new Map<number, FrameRequestCallback>();
      vi.stubGlobal(
        "requestAnimationFrame",
        (callback: FrameRequestCallback) => {
          frames.set(++id, callback);
          return id;
        },
      );
      vi.stubGlobal("cancelAnimationFrame", (handle: number) =>
        frames.delete(handle),
      );
      vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
      const state = createInitialSemanticState();
      const noop = () => undefined;
      const view = render(
        kind === "avatar" ? (
          <BuddyCanvas state={state} />
        ) : (
          <BuddyWorld
            state={state}
            stage={STAGES[0]}
            palette={PALETTES[0]}
            pulse={null}
            pet={undefined}
            nowPlaying={null}
            activeQuest={null}
            activeSpeech={null}
            setupNeeded={false}
            onCanvasEvent={noop}
            onCare={noop}
            onOpenPage={noop}
            onRunMode={noop}
            onDismissSetup={noop}
            onSpeechControl={noop}
          />
        ),
      );
      expect(frames.size).toBeGreaterThan(0);
      hidden(true);
      expect(frames.size).toBe(0);
      hidden(false);
      expect(frames.size).toBeGreaterThan(0);
      view.unmount();
      expect(frames.size).toBe(0);
    },
  );
});

describe("BuddyWorld setup dock", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it.each([
    ["compact", true],
    ["full", false],
  ])(
    "shows the %s setup dock beside a speech bubble only when there is room",
    (_label, compact) => {
      vi.stubGlobal("requestAnimationFrame", () => 0);
      vi.stubGlobal("cancelAnimationFrame", () => undefined);
      vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
      const noop = () => undefined;
      const world = (activeSpeech: { text: string; controls: [] } | null) => (
        <BuddyWorld
          compact={compact}
          state={createInitialSemanticState()}
          stage={STAGES[0]}
          palette={PALETTES[0]}
          pulse={null}
          pet={undefined}
          nowPlaying={null}
          activeQuest={null}
          activeSpeech={activeSpeech}
          setupNeeded
          onCanvasEvent={noop}
          onCare={noop}
          onOpenPage={noop}
          onRunMode={noop}
          onDismissSetup={noop}
          onSpeechControl={noop}
        />
      );
      const view = render(world(null));
      expect(screen.queryByRole("button", { name: "Warm up" })).not.toBeNull();

      view.rerender(world({ text: "One game?", controls: [] }));
      expect(screen.queryByRole("button", { name: "Warm up" }) === null).toBe(
        compact,
      );

      view.rerender(world(null));
      expect(screen.queryByRole("button", { name: "Warm up" })).not.toBeNull();
    },
  );
});
