import type { PropsWithChildren } from "react";
import type { act as DomAct } from "react-dom/test-utils";
import {
  act as rtlAct,
  cleanup,
  render,
  renderHook,
  screen,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Provider } from "react-redux";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import {
  installFakeMicrophone,
  mockVoiceApi,
  transcriptSnapshot,
} from "../__fixtures__/voiceCapture";
import { setUpStore, type AppStore } from "../app/store";
import { MicrophoneButton } from "../components/ChatForm/MicrophoneButton";
import { setApiKey } from "../features/Config/configSlice";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { server } from "../utils/mockServer";
import { useConfig } from "./useConfig";
import { useStreamingVoiceRecording } from "./useStreamingVoiceRecording";

const act = rtlAct as typeof DomAct;

type Bus = ReturnType<typeof catalogEventBus>;

const stores: AppStore[] = [];
let microphone: ReturnType<typeof installFakeMicrophone> | undefined;

function createWrapper(apiKey?: string) {
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "http://127.0.0.1:8313",
      lspPort: 0,
      themeProps: {},
      apiKey,
    },
  });
  stores.push(store);
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  return {
    store,
    wrapper,
    start: () =>
      act(() => {
        store.dispatch(startEventBus());
      }),
  };
}

function renderRecorder(apiKey?: string) {
  const env = createWrapper(apiKey);
  const hook = renderHook(() => useStreamingVoiceRecording(useConfig()), {
    wrapper: env.wrapper,
  });
  return { ...env, ...hook };
}

function recordRequests() {
  const requests: string[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
  });
  return requests;
}

const subscribedSessions = (bus: Bus) =>
  (bus.controls[bus.controls.length - 1]?.replace ?? [])
    .filter((interest) => interest.topic === "voice.transcript")
    .map((interest) =>
      interest.scope.kind === "project"
        ? interest.scope.resource_id
        : undefined,
    );

const chunksOf = (calls: ReturnType<typeof mockVoiceApi>) =>
  calls.filter((call) => call.kind === "chunk");

const audioBytes = (body: Record<string, unknown>) =>
  atob(String(body.audio_data)).length;

function useFakeClock() {
  vi.useFakeTimers({
    toFake: [
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
      "Date",
    ],
  });
}

async function advance(bus: Bus, totalMs: number) {
  await act(async () => {
    for (let elapsed = 0; elapsed < totalMs; elapsed += 5_000) {
      await vi.advanceTimersByTimeAsync(5_000);
      bus.heartbeat();
    }
  });
}

async function push(
  bus: Bus,
  payload: unknown,
  type: "snapshot" | "unavailable" = "snapshot",
) {
  await act(async () => {
    await Promise.resolve();
    bus.update("voice.transcript", payload, type);
  });
}

async function beginRecording(bus: Bus, apiKey?: string) {
  const mic = installFakeMicrophone();
  microphone = mic;
  const calls = mockVoiceApi();
  const recorder = renderRecorder(apiKey);
  recorder.start();
  await act(async () => {
    await recorder.result.current.startRecording();
  });
  const sessionId = calls[0].id;
  await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([sessionId]));
  return { ...recorder, mic, calls, sessionId };
}

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  microphone?.restore();
  microphone = undefined;
  vi.useRealTimers();
});

describe("useStreamingVoiceRecording", () => {
  it("stops capture on an authorization change instead of posting old audio with a new credential", async () => {
    const bus = catalogEventBus();
    const { store, result, mic, calls, sessionId } = await beginRecording(
      bus,
      "original-voice-token",
    );
    await push(bus, transcriptSnapshot(sessionId));
    act(() => mic.pushAudio());

    act(() => {
      store.dispatch(setApiKey("new-voice-token"));
    });

    expect(result.current.isRecording).toBe(false);
    expect(result.current.error).toBe(
      "Voice authorization or endpoint changed",
    );
    expect(mic.track.stop).toHaveBeenCalledOnce();
    expect(calls).toHaveLength(1);
    expect(calls[0].authorization).toBe("Bearer original-voice-token");
  });

  it("creates the session by command before subscribing, streams audio-driven chunks and resolves the final transcript from the ended snapshot", async () => {
    const bus = catalogEventBus();
    const requests = recordRequests();
    const { result, mic, calls, sessionId } = await beginRecording(
      bus,
      "test-voice-token",
    );

    expect(result.current.isRecording).toBe(true);
    expect(calls).toHaveLength(1);
    expect(calls[0]).toMatchObject({ kind: "start", body: {} });
    expect(sessionId).toMatch(/^[0-9a-f-]{36}$/);
    const startAt = requests.indexOf(
      `POST /v1/voice/stream/${sessionId}/start`,
    );
    const subscribeControl = bus.controls.findIndex(
      (control) =>
        control.replace?.some(
          (interest) => interest.topic === "voice.transcript",
        ),
    );
    const controlAt = requests.reduce<number[]>(
      (found, request, index) =>
        request === "POST /v1/event-bus/control" ? [...found, index] : found,
      [],
    )[subscribeControl];
    expect(startAt).toBeGreaterThanOrEqual(0);
    expect(startAt).toBeLessThan(controlAt);

    await push(bus, transcriptSnapshot(sessionId));
    act(() => {
      for (let frame = 0; frame < 4; frame++) mic.pushAudio(4096);
    });
    await vi.waitFor(() => expect(chunksOf(calls)).toHaveLength(1));
    expect(chunksOf(calls)[0]).toMatchObject({
      id: sessionId,
      body: { is_final: false },
    });
    expect(audioBytes(chunksOf(calls)[0].body)).toBe(4 * 4096 * 2);

    await push(
      bus,
      transcriptSnapshot("another-session", { text: "stranger" }),
    );
    await push(
      bus,
      transcriptSnapshot(sessionId, { text: "hello", duration_ms: 1000 }),
    );
    await vi.waitFor(() => expect(result.current.transcript).toBe("hello"));

    act(() => mic.pushAudio(1000));
    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      await Promise.resolve();
    });
    await vi.waitFor(() => expect(chunksOf(calls)).toHaveLength(2));
    expect(chunksOf(calls)[1]).toMatchObject({ body: { is_final: true } });
    expect(audioBytes(chunksOf(calls)[1].body)).toBe(2000);
    for (const call of calls) {
      expect(call).toMatchObject({
        authorization: "Bearer test-voice-token",
        credentials: "same-origin",
        redirect: "error",
      });
    }
    expect(result.current.isFinishing).toBe(true);
    expect(result.current.isRecording).toBe(false);

    await push(
      bus,
      transcriptSnapshot(sessionId, {
        state: "ended",
        text: "hello world",
        is_final: true,
        duration_ms: 2000,
      }),
    );
    await expect(pending.current).resolves.toBe("hello world");
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isRecording: false,
        isFinishing: false,
        transcript: "hello world",
        error: null,
      }),
    );
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(mic.track.stop).toHaveBeenCalled();
    expect(mic.context().close).toHaveBeenCalled();
    expect(
      requests
        .filter((request) => request.includes("/v1/voice/"))
        .every((request) =>
          /^POST \/v1\/voice\/stream\/[^/]+\/(start|chunk)$/.test(request),
        ),
    ).toBe(true);
    expect(
      requests.filter(
        (request) =>
          !/\/v1\/event-bus(\/control)?$/.test(request) &&
          !request.includes("/v1/voice/"),
      ),
    ).toEqual([]);
  });

  it("sends the last chunk only after the transcript subscription delivered its first snapshot", async () => {
    const bus = catalogEventBus();
    const { result, calls, sessionId } = await beginRecording(bus);

    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      await Promise.resolve();
    });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(chunksOf(calls)).toHaveLength(0);
    expect(result.current.isFinishing).toBe(true);

    await push(bus, transcriptSnapshot(sessionId));
    await vi.waitFor(() => expect(chunksOf(calls)).toHaveLength(1));
    expect(chunksOf(calls)[0]).toMatchObject({
      body: { audio_data: "", is_final: true },
    });
    await push(
      bus,
      transcriptSnapshot(sessionId, {
        state: "ended",
        text: "",
        is_final: true,
      }),
    );
    await expect(pending.current).resolves.toBe("");
  });

  it("rejects the final transcript visibly when the engine reports a transcription error", async () => {
    const bus = catalogEventBus();
    const { result, mic, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));

    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      pending.current.catch(() => undefined);
      await Promise.resolve();
    });
    await push(
      bus,
      transcriptSnapshot(sessionId, {
        state: "error",
        text: "partial",
        error: "Voice feature not enabled",
      }),
    );
    await expect(pending.current).rejects.toThrow("Voice feature not enabled");
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isRecording: false,
        isFinishing: false,
        error: "Voice feature not enabled",
      }),
    );
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(mic.track.stop).toHaveBeenCalled();
  });

  it("treats a vanished transcript topic as fatal but ignores the transient unavailable frame", async () => {
    const bus = catalogEventBus();
    const { result, mic, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));

    await push(bus, { code: "unavailable" }, "unavailable");
    expect(result.current.isRecording).toBe(true);
    expect(result.current.error).toBeNull();

    await push(bus, { code: "not_found" }, "unavailable");
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isRecording: false,
        isFinishing: false,
        error: "Voice transcript stream is unavailable (not_found)",
      }),
    );
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(mic.track.stop).toHaveBeenCalled();
  });

  it("cancels recording on the first Escape while the microphone hint is open", async () => {
    const user = userEvent.setup();
    const bus = catalogEventBus();
    const mic = installFakeMicrophone();
    microphone = mic;
    const calls = mockVoiceApi();
    const { wrapper, start } = createWrapper();
    render(<MicrophoneButton onTranscript={vi.fn()} />, { wrapper });
    start();
    const button = await screen.findByRole("button", { name: "Voice input" });
    await user.click(button);
    await vi.waitFor(() =>
      expect(button).toHaveAttribute("aria-pressed", "true"),
    );
    await vi.waitFor(() =>
      expect(subscribedSessions(bus)).toEqual([calls[0].id]),
    );
    await user.tab();
    await user.tab();
    expect(button).toHaveFocus();
    expect(screen.getByRole("tooltip")).toHaveTextContent("Voice input");
    expect(mic.track.stop).not.toHaveBeenCalled();
    await user.keyboard("{Escape}");
    expect(mic.track.stop).toHaveBeenCalledOnce();
    expect(button).toHaveAttribute("aria-pressed", "false");
    expect(screen.queryByRole("tooltip")).toBeNull();
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(chunksOf(calls)).toHaveLength(0);
  });

  it("cancels without sending anything further and drops the subscription", async () => {
    const bus = catalogEventBus();
    const { result, mic, calls, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));

    act(() => result.current.cancelRecording());
    expect(result.current).toMatchObject({
      isRecording: false,
      isFinishing: false,
      transcript: "",
    });
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(mic.track.stop).toHaveBeenCalled();
    expect(mic.context().processor.onaudioprocess).toBeNull();
    expect(chunksOf(calls)).toHaveLength(0);
  });

  it("surfaces a failed session start and leaves no subscription behind", async () => {
    const bus = catalogEventBus();
    const mic = installFakeMicrophone();
    microphone = mic;
    const calls = mockVoiceApi({ startFails: "voice unavailable" });
    const { result, start } = renderRecorder();
    start();

    await act(async () => {
      await expect(result.current.startRecording()).rejects.toThrow(
        "voice unavailable",
      );
    });
    expect(calls).toHaveLength(1);
    expect(result.current.isRecording).toBe(false);
    expect(mic.getUserMedia).not.toHaveBeenCalled();
    expect(subscribedSessions(bus)).toEqual([]);
  });

  it("releases the session subscription when the microphone is denied", async () => {
    const bus = catalogEventBus();
    const mic = installFakeMicrophone({ permission: "denied" });
    microphone = mic;
    const calls = mockVoiceApi();
    const { result, start } = renderRecorder();
    start();

    await act(async () => {
      await expect(result.current.startRecording()).rejects.toThrow(
        "Permission denied",
      );
    });
    expect(calls).toHaveLength(1);
    expect(result.current.isRecording).toBe(false);
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(mic.track.stop).not.toHaveBeenCalled();
  });

  it("flushes audio only when a second of samples was captured, never on a timer", async () => {
    useFakeClock();
    const bus = catalogEventBus();
    const mic = installFakeMicrophone();
    microphone = mic;
    const calls = mockVoiceApi();
    const { result, start } = renderRecorder();
    start();
    await vi.waitFor(() => expect(bus.controls).toHaveLength(1));
    await advance(bus, 5_000);
    const idleTimers = vi.getTimerCount();

    await act(async () => {
      await result.current.startRecording();
    });
    const sessionId = calls[0].id;
    await vi.waitFor(() =>
      expect(subscribedSessions(bus)).toEqual([sessionId]),
    );
    await push(bus, transcriptSnapshot(sessionId));
    await advance(bus, 5_000);
    expect(vi.getTimerCount()).toBeLessThanOrEqual(idleTimers);

    act(() => mic.pushAudio(4096));
    await advance(bus, 25_000);
    expect(chunksOf(calls)).toHaveLength(0);
    expect(vi.getTimerCount()).toBeLessThanOrEqual(idleTimers);

    await push(bus, transcriptSnapshot(sessionId, { text: "tail" }));
    await vi.waitFor(() => expect(result.current.transcript).toBe("... tail"));

    act(() => {
      for (let frame = 0; frame < 3; frame++) mic.pushAudio(4096);
    });
    await vi.waitFor(() => expect(chunksOf(calls)).toHaveLength(1));
    expect(audioBytes(chunksOf(calls)[0].body)).toBe(4 * 4096 * 2);
    expect(calls.every((call) => call.id === sessionId)).toBe(true);
  });

  it("settles a pending stop with an empty transcript when the recording is cancelled while finishing, without sending the last chunk", async () => {
    const bus = catalogEventBus();
    const { result, mic, calls, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));
    let release: () => void = () => undefined;
    mic.context().close.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );

    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      await Promise.resolve();
    });
    expect(result.current.isFinishing).toBe(true);
    act(() => result.current.cancelRecording());
    expect(result.current.isFinishing).toBe(false);
    release();

    await expect(pending.current).resolves.toBe("");
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([]));
    expect(result.current.error).toBeNull();
    expect(calls.filter((call) => call.kind === "chunk")).toEqual([]);
  });

  it("settles a pending stop with an empty transcript when the hook unmounts", async () => {
    const bus = catalogEventBus();
    const { result, unmount, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));

    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      await Promise.resolve();
    });
    unmount();

    await expect(pending.current).resolves.toBe("");
  });

  it("does not let a failing chunk of a cancelled recording fail the recording that replaced it", async () => {
    const bus = catalogEventBus();
    const { result, mic, calls, sessionId } = await beginRecording(bus);
    await push(bus, transcriptSnapshot(sessionId));
    const gate: { open: () => void } = { open: () => undefined };
    const opened = new Promise<void>((resolve) => {
      gate.open = resolve;
    });
    const started: string[] = [];
    const answered: string[] = [];
    server.use(
      http.post("*/v1/voice/stream/:id/chunk", async ({ params }) => {
        started.push(String(params.id));
        await opened;
        answered.push(String(params.id));
        return new HttpResponse("session vanished", { status: 404 });
      }),
    );

    act(() => {
      for (let frame = 0; frame < 4; frame++) mic.pushAudio(4096);
    });
    await vi.waitFor(() => expect(started).toEqual([sessionId]));
    act(() => result.current.cancelRecording());
    await act(async () => {
      await result.current.startRecording();
    });
    const second = calls.filter((call) => call.kind === "start")[1].id;
    expect(second).not.toBe(sessionId);
    await vi.waitFor(() => expect(subscribedSessions(bus)).toEqual([second]));

    gate.open();
    await vi.waitFor(() => expect(answered).toEqual([sessionId]));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(result.current.isRecording).toBe(true);
    expect(result.current.error).toBeNull();
    expect(subscribedSessions(bus)).toEqual([second]);
  });

  it("fails visibly instead of finishing forever when the event bus fails terminally", async () => {
    const bus = catalogEventBus();
    const { result } = await beginRecording(bus);

    const pending: { current?: Promise<string> } = {};
    await act(async () => {
      pending.current = result.current.stopRecording();
      pending.current.catch(() => undefined);
      await Promise.resolve();
    });
    expect(result.current.isFinishing).toBe(true);

    await act(async () => {
      await Promise.resolve();
      bus.revoke();
    });
    await expect(pending.current).rejects.toThrow(
      "Event bus connection failed",
    );
    await vi.waitFor(() =>
      expect(result.current).toMatchObject({
        isRecording: false,
        isFinishing: false,
        error: "Event bus connection failed",
      }),
    );
  });

  it("ignores a second start while a session is already active", async () => {
    const bus = catalogEventBus();
    const { result, mic, calls } = await beginRecording(bus);

    await act(async () => {
      await result.current.startRecording();
    });

    expect(calls.filter((call) => call.kind === "start")).toHaveLength(1);
    expect(mic.getUserMedia).toHaveBeenCalledTimes(1);
    expect(mic.contexts()).toHaveLength(1);
    expect(result.current.isRecording).toBe(true);
  });
});
