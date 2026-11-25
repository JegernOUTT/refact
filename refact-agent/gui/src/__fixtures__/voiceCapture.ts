import { http, HttpResponse } from "msw";
import { vi } from "vitest";
import { server } from "../utils/mockServer";

type AudioProcessEvent = {
  inputBuffer: { getChannelData: (channel: number) => Float32Array };
};

class FakeScriptProcessor {
  onaudioprocess: ((event: AudioProcessEvent) => void) | null = null;
  readonly connect = vi.fn();
  readonly disconnect = vi.fn();
}

class FakeAudioContext {
  static instances: FakeAudioContext[] = [];
  readonly destination = {};
  readonly processor = new FakeScriptProcessor();
  readonly close = vi.fn(() => Promise.resolve());

  constructor(readonly options: { sampleRate: number }) {
    FakeAudioContext.instances.push(this);
  }

  createMediaStreamSource() {
    return { connect: vi.fn() };
  }

  createScriptProcessor() {
    return this.processor;
  }
}

export function installFakeMicrophone(
  options: { permission?: "granted" | "denied" } = {},
) {
  const track = { stop: vi.fn() };
  const stream = { getTracks: () => [track] };
  const getUserMedia = vi.fn(() =>
    options.permission === "denied"
      ? Promise.reject(new Error("Permission denied"))
      : Promise.resolve(stream),
  );
  FakeAudioContext.instances = [];
  vi.stubGlobal("AudioContext", FakeAudioContext);
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: { getUserMedia },
  });
  const context = () =>
    FakeAudioContext.instances[FakeAudioContext.instances.length - 1];
  return {
    track,
    getUserMedia,
    context,
    contexts: () => FakeAudioContext.instances,
    pushAudio(samples = 4096, level = 0.5) {
      context().processor.onaudioprocess?.({
        inputBuffer: {
          getChannelData: () => new Float32Array(samples).fill(level),
        },
      });
    },
    restore() {
      vi.unstubAllGlobals();
      Reflect.deleteProperty(navigator, "mediaDevices");
    },
  };
}

export type VoiceApiCall = {
  kind: "start" | "chunk";
  id: string;
  body: Record<string, unknown>;
  authorization: string | null;
  credentials: RequestCredentials;
  redirect: RequestRedirect;
};

export function mockVoiceApi(options: { startFails?: string } = {}) {
  const calls: VoiceApiCall[] = [];
  const record = async (
    kind: VoiceApiCall["kind"],
    id: string,
    request: Request,
  ) => {
    const text = await request.text();
    calls.push({
      kind,
      id,
      body: text ? (JSON.parse(text) as Record<string, unknown>) : {},
      authorization: request.headers.get("authorization"),
      credentials: request.credentials,
      redirect: request.redirect,
    });
  };
  server.use(
    http.post("*/v1/voice/stream/:id/start", async ({ params, request }) => {
      await record("start", String(params.id), request);
      return options.startFails
        ? new HttpResponse(options.startFails, { status: 500 })
        : HttpResponse.json({ status: "ok" });
    }),
    http.post("*/v1/voice/stream/:id/chunk", async ({ params, request }) => {
      await record("chunk", String(params.id), request);
      return HttpResponse.json({ status: "ok" });
    }),
  );
  return calls;
}

export function transcriptSnapshot(
  sessionId: string,
  overrides: Partial<{
    state: "active" | "ended" | "error";
    text: string;
    is_final: boolean;
    duration_ms: number;
    error: string | null;
  }> = {},
) {
  return {
    session_id: sessionId,
    state: "active",
    text: "",
    is_final: false,
    duration_ms: 0,
    error: null,
    ...overrides,
  };
}
