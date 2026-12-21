import { z } from "zod";
import { buildApiUrl } from "../../services/refact/apiUrl";
import type { EngineApiConnection } from "../../services/refact/chatCommands";

type VoiceConnection = EngineApiConnection & { apiKey?: string | null };

export type VoiceTransport = {
  close: () => void;
  setMicMuted: (muted: boolean) => void;
  setSpeakerMuted: (muted: boolean) => void;
  interrupt: () => void;
};

// The question voice asked the caller; a reply carrying it answers exactly this instance.
export type VoiceOffer = { tool_call_id: string; asked_at_ms: number };
// Set when the caller replied to Refact's question rather than making a request.
export type VoiceReply = { question?: VoiceOffer };

export type VoiceTransportEvents = {
  connected: () => void;
  transcript: (role: "user" | "assistant", text: string, done: boolean) => void;
  level: (level: number, speaking: boolean) => void;
  task: (
    text: string,
    signal: AbortSignal,
    reply?: VoiceReply,
  ) => Promise<string | { text: string; clientMessageId: string }>;
  disconnected: (message: string) => void;
};

// Task reply codes: the engine speaks the question the chat waits on, by its
// tool call id, or says the question a spoken answer was meant for has closed.
export const QUESTION = "question:";
export const QUESTION_CLOSED = "question_closed";
const CONNECT_TIMEOUT_MS = 30_000;
const METER_INTERVAL_MS = 100;
const MAX_LINE_CHARS = 1024 * 1024;
const MAX_REPLY_CHARS = 4000;
const MAX_ERROR_CHARS = 240;
const PLAYBACK_ERROR =
  "Could not play voice audio. Allow audio playback and try again.";

const callEvent = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("answer"),
    sdp: z.string().min(1),
    session: z.string().min(1),
  }),
  z.object({
    type: z.literal("transcript"),
    role: z.enum(["user", "assistant"]),
    text: z.string(),
    done: z.boolean(),
  }),
  z.object({
    type: z.literal("task"),
    id: z.string().min(1),
    text: z.string(),
    answer: z.boolean().optional(),
    question: z
      .object({
        tool_call_id: z.string().min(1),
        asked_at_ms: z.number().int().nonnegative(),
      })
      .optional(),
  }),
  z.object({ type: z.literal("error"), message: z.string() }),
  z.object({ type: z.literal("closed") }),
  z.object({ type: z.literal("ping") }),
]);

// Only our own messages and the engine's curated error events may reach the UI.
// Fetch, SDP and parsing exceptions can contain credentials or private content.
class CallError extends Error {}
class Refused extends CallError {}

async function readEvents(
  body: ReadableStream<Uint8Array>,
  signal: AbortSignal,
  receive: (event: z.infer<typeof callEvent>) => Promise<void>,
) {
  const reader = body.getReader();
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let pending = "";
  const cancel = () => {
    // Fetch may already have errored this reader when aborting the request.
    void reader.cancel().catch(() => undefined);
  };
  signal.addEventListener("abort", cancel);
  try {
    while (!signal.aborted) {
      const chunk = await reader.read();
      if (chunk.done) return;
      const lines = (
        pending + decoder.decode(chunk.value, { stream: true })
      ).split("\n");
      pending = lines.pop() ?? "";
      if (pending.length > MAX_LINE_CHARS)
        throw new CallError("Invalid voice event.");
      for (const line of lines) {
        signal.throwIfAborted();
        if (line.length > MAX_LINE_CHARS)
          throw new CallError("Invalid voice event.");
        if (line.trim()) await receive(callEvent.parse(JSON.parse(line)));
      }
    }
  } finally {
    signal.removeEventListener("abort", cancel);
    if (!signal.aborted) cancel();
    reader.releaseLock();
  }
}

// There is no trickle ICE endpoint: use the updated localDescription, not the
// initial offer. Hangup must also settle this wait if gathering never finishes.
function waitForIce(peer: RTCPeerConnection, signal: AbortSignal) {
  return new Promise<void>((resolve) => {
    const check = () => {
      if (signal.aborted || peer.iceGatheringState === "complete") {
        peer.onicegatheringstatechange = null;
        signal.removeEventListener("abort", check);
        resolve();
      }
    };
    peer.onicegatheringstatechange = check;
    signal.addEventListener("abort", check);
    check();
  });
}

function meter(context: AudioContext, stream: MediaStream) {
  const analyser = context.createAnalyser();
  // Never route the microphone to the speakers.
  context.createMediaStreamSource(stream).connect(analyser);
  const samples = new Float32Array(analyser.fftSize);
  return () => {
    analyser.getFloatTimeDomainData(samples);
    let sum = 0;
    for (const sample of samples) sum += sample * sample;
    return Math.min(1, Math.sqrt(sum / samples.length) * 4);
  };
}

function isNewTurn(data: unknown) {
  if (typeof data !== "string") return false;
  if (data === "turn.created" || data === "media.turn.created") return true;
  if (!data.startsWith("{")) return false;
  const event: unknown = JSON.parse(data);
  return (
    typeof event === "object" &&
    event !== null &&
    "type" in event &&
    (event.type === "turn.created" || event.type === "media.turn.created")
  );
}

export function startVoiceTransport(
  connection: VoiceConnection,
  events: VoiceTransportEvents,
  target: { chatId: string; revision: string },
): VoiceTransport {
  // A permission prompt can outlive a change of engine, account or active chat.
  const { apiKey, ...engine } = connection;
  const { chatId, revision } = target;
  const controller = new AbortController();
  const { signal } = controller;
  let peer: RTCPeerConnection | undefined;
  let channel: RTCDataChannel | undefined;
  let mic: MediaStream | undefined;
  let remote: MediaStreamTrack | undefined;
  let audio: HTMLAudioElement | undefined;
  let context: AudioContext | undefined;
  let deadline: number | undefined;
  let interval: number | undefined;
  let micMuted = false;
  let speakerMuted = false;
  let interrupted = false;

  function close() {
    if (signal.aborted) return;
    controller.abort();
    window.clearTimeout(deadline);
    window.clearInterval(interval);
    mic?.getTracks().forEach((track) => track.stop());
    remote?.stop();
    if (audio) {
      audio.pause();
      audio.srcObject = null;
    }
    channel?.close();
    peer?.close();
    if (context && context.state !== "closed") void context.close().catch(fail);
  }

  function disconnect(message: string) {
    if (signal.aborted) return;
    close();
    events.disconnected(message);
  }

  function fail(error: unknown) {
    disconnect(
      error instanceof CallError
        ? error.message
        : "Voice call failed. Please try again.",
    );
  }

  async function post(action: "subscribe" | "reply", body: object) {
    const response = await fetch(
      buildApiUrl(engine, `/v1/voice/call/${action}`),
      {
        method: "POST",
        credentials: "same-origin",
        redirect: "error",
        cache: "no-store",
        signal,
        headers: {
          "Content-Type": "application/json",
          ...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
        },
        body: JSON.stringify(body),
      },
    );
    if (response.status === 403)
      throw new Refused("Voice calls are only available to the host.");
    if (response.status === 409)
      throw new Refused("The chat changed or a voice call is already open.");
    if (!response.ok)
      throw new CallError("The engine could not process the voice call.");
    return response;
  }

  async function reply(
    session: string,
    id: string,
    request: string,
    answer?: VoiceReply,
  ) {
    const result = await events.task(request, signal, answer);
    if (signal.aborted) return;
    const message = typeof result === "string" ? result : result.text;
    const text = Array.from(message).slice(0, MAX_REPLY_CHARS).join("");
    if (typeof result === "string") {
      try {
        await post("reply", { session, id, text });
      } catch (error) {
        // The chat may have moved past its question before voice could ask it.
        if (!(error instanceof Refused) || !text.startsWith(QUESTION))
          throw error;
        await post("reply", { session, id, text: "unavailable" });
      }
      return;
    }
    try {
      await post("reply", {
        session,
        id,
        text,
        client_message_id: result.clientMessageId,
      });
    } catch (error) {
      // The engine refuses an answer the chat has moved past or may not share.
      // Only a refused fallback means the call itself is gone.
      if (!(error instanceof Refused)) throw error;
      await post("reply", { session, id, text: "unavailable" });
    }
  }

  async function subscribe(pc: RTCPeerConnection, sdp: string) {
    const response = await post("subscribe", {
      sdp,
      chat_id: chatId,
      settings_revision: revision,
    });
    if (signal.aborted) return;
    if (!response.body)
      throw new CallError("The engine returned no voice stream.");
    let session: string | undefined;
    const tasks = new Set<string>();
    await readEvents(response.body, signal, async (event) => {
      switch (event.type) {
        case "ping":
          return;
        case "closed":
          disconnect("Voice call ended.");
          return;
        case "error":
          disconnect(
            event.message.slice(0, MAX_ERROR_CHARS) || "Voice call failed.",
          );
          return;
        case "answer":
          if (session) throw new CallError("Unexpected voice answer.");
          await pc.setRemoteDescription({ type: "answer", sdp: event.sdp });
          session = event.session;
          return;
        case "transcript":
          if (!session) throw new CallError("Missing voice answer.");
          events.transcript(event.role, event.text, event.done);
          return;
        case "task":
          if (!session || tasks.has(event.id))
            throw new CallError("Unexpected voice task.");
          tasks.add(event.id);
          // A task can wait on user approval. It must not stall the event stream.
          void reply(
            session,
            event.id,
            event.text,
            event.answer ? { question: event.question } : undefined,
          ).catch(fail);
      }
    });
    disconnect("Voice call disconnected.");
  }

  function updateSpeaker() {
    if (audio) audio.muted = speakerMuted || interrupted;
  }

  async function start() {
    const devices =
      typeof navigator === "undefined" ? undefined : navigator.mediaDevices;
    if (
      typeof RTCPeerConnection !== "function" ||
      typeof AudioContext !== "function" ||
      typeof devices?.getUserMedia !== "function"
    ) {
      throw new CallError(
        "Voice calls require microphone access and WebRTC in a secure browser.",
      );
    }

    // Start Web Audio during the user gesture, before the permission prompt.
    const ctx = new AudioContext();
    context = ctx;
    const resumed = ctx.resume().catch(() => disconnect(PLAYBACK_ERROR));
    const stream = await devices
      .getUserMedia({
        audio: { echoCancellation: true },
        video: false,
      })
      .catch(() => {
        throw new CallError(
          "Could not access the microphone. Check microphone permissions and try again.",
        );
      });
    if (signal.aborted) {
      stream.getTracks().forEach((track) => track.stop());
      return;
    }
    mic = stream;
    const tracks = stream.getAudioTracks();
    if (tracks.length !== 1)
      throw new CallError("Voice calls require one microphone.");
    const [track] = tracks;
    track.enabled = !micMuted;
    track.onended = () => disconnect("Microphone disconnected.");
    deadline = window.setTimeout(
      () => disconnect("Voice connection timed out."),
      CONNECT_TIMEOUT_MS,
    );
    await resumed;
    signal.throwIfAborted();

    const pc = new RTCPeerConnection({ iceServers: [] });
    peer = pc;
    const inputLevel = meter(ctx, stream);
    let outputLevel: (() => number) | undefined;
    const lost = () => disconnect("Voice call disconnected.");
    pc.onconnectionstatechange = () => {
      if (signal.aborted) return;
      if (["disconnected", "failed", "closed"].includes(pc.connectionState))
        lost();
      if (pc.connectionState === "connected" && interval === undefined) {
        window.clearTimeout(deadline);
        interval = window.setInterval(() => {
          if (signal.aborted) return;
          const input = micMuted ? 0 : inputLevel();
          const output = audio?.muted ? 0 : outputLevel?.() ?? 0;
          events.level(Math.max(input, output), output > 0.05);
        }, METER_INTERVAL_MS);
        events.connected();
      }
    };
    pc.ontrack = ({ track }) => {
      if (signal.aborted || track.kind !== "audio" || remote) {
        track.stop();
        return;
      }
      remote = track;
      track.onended = lost;
      const play = async () => {
        const output = new MediaStream([track]);
        outputLevel = meter(ctx, output);
        audio = new Audio();
        updateSpeaker();
        audio.autoplay = true;
        audio.onerror = () => disconnect(PLAYBACK_ERROR);
        audio.srcObject = output;
        await audio.play();
      };
      void play().catch(() => disconnect(PLAYBACK_ERROR));
    };
    pc.addTrack(track, stream);
    channel = pc.createDataChannel("oai-events");
    channel.onclose = lost;
    channel.onerror = lost;
    channel.onmessage = ({ data }) => {
      if (signal.aborted || !interrupted) return;
      // turn.done can precede playout of buffered audio. Only unmute on a new turn.
      try {
        if (isNewTurn(data)) {
          interrupted = false;
          updateSpeaker();
        }
      } catch {
        disconnect("Invalid voice turn event.");
      }
    };
    const offer = await pc.createOffer();
    signal.throwIfAborted();
    await pc.setLocalDescription(offer);
    signal.throwIfAborted();
    await waitForIce(pc, signal);
    signal.throwIfAborted();
    const sdp = pc.localDescription?.sdp;
    if (!sdp) throw new CallError("Could not prepare voice connection.");
    await subscribe(pc, sdp);
  }

  void start().catch(fail);
  return {
    close,
    setMicMuted(muted) {
      if (signal.aborted) return;
      micMuted = muted;
      mic?.getAudioTracks().forEach((track) => {
        track.enabled = !muted;
      });
    },
    setSpeakerMuted(muted) {
      if (signal.aborted) return;
      speakerMuted = muted;
      updateSpeaker();
    },
    interrupt() {
      if (signal.aborted) return;
      interrupted = true;
      updateSpeaker();
    },
  };
}
