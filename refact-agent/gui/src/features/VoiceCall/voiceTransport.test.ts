import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  startVoiceTransport,
  type VoiceTransportEvents,
} from "./voiceTransport";

const target = { chatId: "pinned", revision: "settings-1" };
const answer = { type: "answer", sdp: "remote-sdp", session: "call-1" };
const task = { type: "task", id: "request-1", text: "Check this change" };
const caption = {
  type: "transcript",
  role: "assistant",
  text: "Hello 🌍",
  done: true,
};
const flush = () => vi.advanceTimersByTimeAsync(0);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

function audioTrack() {
  return { kind: "audio", enabled: true, stop: vi.fn(), onended: vi.fn() };
}

function browser() {
  const input = audioTrack();
  const output = audioTrack();
  const mic = { getTracks: () => [input], getAudioTracks: () => [input] };
  const getUserMedia = vi.fn(() => Promise.resolve(mic));
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia } });
  vi.stubGlobal(
    "MediaStream",
    class {
      constructor(readonly tracks: unknown[]) {}
    },
  );
  const audio = {
    muted: false,
    autoplay: false,
    srcObject: null,
    play: vi.fn(() => Promise.resolve()),
    pause: vi.fn(),
  };
  vi.stubGlobal(
    "Audio",
    vi.fn(() => audio),
  );
  const samples = { input: 0.125, output: 0 };
  const analyser = (source: keyof typeof samples) => ({
    fftSize: 16,
    getFloatTimeDomainData: (buffer: Float32Array) =>
      buffer.fill(samples[source]),
  });
  const context = {
    resume: vi.fn(() => Promise.resolve()),
    close: vi.fn(() => Promise.resolve()),
    createAnalyser: vi
      .fn()
      .mockReturnValueOnce(analyser("input"))
      .mockReturnValueOnce(analyser("output")),
    createMediaStreamSource: vi.fn(() => ({ connect: vi.fn() })),
  };
  vi.stubGlobal(
    "AudioContext",
    vi.fn(() => context),
  );
  const channel = {
    close: vi.fn(),
    onmessage: vi.fn<(event: { data: string }) => void>(),
  };
  const peer = {
    addTrack: vi.fn(),
    createDataChannel: vi.fn(() => channel),
    createOffer: vi.fn(() =>
      Promise.resolve({ type: "offer", sdp: "initial-sdp" }),
    ),
    setLocalDescription: vi.fn(() => Promise.resolve()),
    setRemoteDescription: vi.fn(() => Promise.resolve()),
    localDescription: { sdp: "gathered-sdp" },
    iceGatheringState: "complete",
    connectionState: "new",
    onicegatheringstatechange: vi.fn(),
    onconnectionstatechange: vi.fn(),
    ontrack: vi.fn<(event: { track: typeof output }) => void>(),
    close: vi.fn(),
  };
  const createPeer = vi.fn(() => peer);
  vi.stubGlobal("RTCPeerConnection", createPeer);

  let stream!: ReadableStreamDefaultController<Uint8Array>;
  const cancel = vi.fn();
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      stream = controller;
    },
    cancel,
  });
  const request = vi.fn((url: string, _init: RequestInit) =>
    Promise.resolve(new Response(url.endsWith("/subscribe") ? body : null)),
  );
  vi.stubGlobal("fetch", request);
  const send = (...items: object[]) => {
    stream.enqueue(
      new TextEncoder().encode(
        items.map((item) => JSON.stringify(item) + "\n").join(""),
      ),
    );
  };
  const events = {
    connected: vi.fn(),
    level: vi.fn(),
    transcript: vi.fn(),
    task: vi.fn<VoiceTransportEvents["task"]>().mockResolvedValue("Done"),
    disconnected: vi.fn<VoiceTransportEvents["disconnected"]>(),
  };
  const start = (apiKey?: string) =>
    startVoiceTransport(
      apiKey
        ? { lspUrl: "https://engine.test/project/v1", apiKey }
        : { engineServed: true },
      events,
      target,
    );
  const connect = async () => {
    send(answer);
    await flush();
    peer.ontrack({ track: output });
    peer.connectionState = "connected";
    peer.onconnectionstatechange();
    await flush();
  };
  return {
    start,
    connect,
    input,
    output,
    mic,
    getUserMedia,
    audio,
    samples,
    context,
    createPeer,
    peer,
    channel,
    request,
    send,
    stream,
    cancel,
    events,
  };
}

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("voice transport", () => {
  it("posts the gathered offer for the pinned chat, applies the answer and decodes split UTF-8 deltas in order", async () => {
    const b = browser();
    b.peer.iceGatheringState = "gathering";
    b.start();
    await flush();
    expect(b.getUserMedia).toHaveBeenCalledWith({
      audio: { echoCancellation: true },
      video: false,
    });
    expect(b.createPeer).toHaveBeenCalledWith({ iceServers: [] });
    expect(b.peer.addTrack).toHaveBeenCalledWith(b.input, b.mic);
    expect(b.peer.createDataChannel).toHaveBeenCalledWith("oai-events");
    expect(b.peer.setLocalDescription).toHaveBeenCalledWith({
      type: "offer",
      sdp: "initial-sdp",
    });
    expect(b.request).not.toHaveBeenCalled();
    b.peer.iceGatheringState = "complete";
    b.peer.onicegatheringstatechange();
    await flush();
    const [url, init] = b.request.mock.calls[0];
    expect(url).toBe("/v1/voice/call/subscribe");
    expect(init).toMatchObject({
      method: "POST",
      redirect: "error",
      credentials: "same-origin",
      body: JSON.stringify({
        sdp: "gathered-sdp",
        chat_id: target.chatId,
        settings_revision: target.revision,
      }),
    });
    expect(init.headers).toEqual({ "Content-Type": "application/json" });
    b.send({ type: "ping" }, answer, {
      ...caption,
      role: "user",
      text: "He",
      done: false,
    });
    const bytes = new TextEncoder().encode(JSON.stringify(caption) + "\r\n");
    const split = bytes.indexOf(0xf0) + 1;
    b.stream.enqueue(bytes.slice(0, split));
    await flush();
    expect(b.peer.setRemoteDescription).toHaveBeenCalledWith({
      type: "answer",
      sdp: "remote-sdp",
    });
    expect(b.events.connected).not.toHaveBeenCalled();
    expect(b.events.transcript.mock.calls).toEqual([["user", "He", false]]);
    b.stream.enqueue(bytes.slice(split));
    b.stream.close();
    await flush();
    expect(b.events.transcript).toHaveBeenLastCalledWith(
      "assistant",
      "Hello 🌍",
      true,
    );
    expect(b.events.disconnected).toHaveBeenCalledOnce();
    expect(init.signal?.aborted).toBe(true);
    expect(b.input.stop).toHaveBeenCalledOnce();
    expect(b.peer.close).toHaveBeenCalledOnce();
  });

  it("applies pending mutes, plays audio, meters both sides, and interrupts only until the next turn", async () => {
    const b = browser();
    const call = b.start();
    call.setMicMuted(true);
    call.setSpeakerMuted(true);
    await b.connect();
    expect(b.events.connected).toHaveBeenCalledOnce();
    expect(b.input.enabled).toBe(false);
    expect(b.audio).toMatchObject({
      autoplay: true,
      srcObject: { tracks: [b.output] },
      muted: true,
    });
    expect(b.audio.play).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(100);
    expect(b.events.level.mock.calls).toEqual([[0, false]]);
    call.setMicMuted(false);
    expect(b.input.enabled).toBe(true);
    await vi.advanceTimersByTimeAsync(100);
    expect(b.events.level).toHaveBeenLastCalledWith(0.5, false);
    call.setSpeakerMuted(false);
    b.samples.output = 0.7;
    await vi.advanceTimersByTimeAsync(100);
    expect(b.events.level).toHaveBeenLastCalledWith(1, true);
    call.interrupt();
    b.channel.onmessage({ data: JSON.stringify({ type: "turn.done" }) });
    expect(b.audio.muted).toBe(true);
    await vi.advanceTimersByTimeAsync(100);
    expect(b.events.level).toHaveBeenLastCalledWith(0.5, false);
    b.channel.onmessage({ data: JSON.stringify({ type: "turn.created" }) });
    expect(b.audio.muted).toBe(false);
    call.setSpeakerMuted(true);
    call.interrupt();
    b.channel.onmessage({ data: "turn.created" });
    expect(b.audio.muted).toBe(true);
    call.setSpeakerMuted(false);
    expect(b.audio.muted).toBe(false);
    call.close();
    call.close();
    b.peer.onconnectionstatechange();
    await vi.advanceTimersByTimeAsync(31_000);
    expect(b.events.level).toHaveBeenCalledTimes(4);
    expect(b.events.connected).toHaveBeenCalledOnce();
    expect(b.events.disconnected).not.toHaveBeenCalled();
    expect(b.audio.pause).toHaveBeenCalledOnce();
    expect(b.audio.srcObject).toBeNull();
    expect(b.cancel).toHaveBeenCalledOnce();
    for (const release of [
      b.input.stop,
      b.output.stop,
      b.channel.close,
      b.peer.close,
      b.context.close,
    ]) {
      expect(release).toHaveBeenCalledOnce();
    }
  });

  it("keeps reading while tasks await approval; posts one bounded reply with the same private credentials and signal", async () => {
    const b = browser();
    const approval = deferred<string>();
    b.events.task.mockReturnValueOnce(approval.promise);
    const call = b.start("fixture-token");
    b.send(answer, task, caption);
    await flush();
    expect(b.events.transcript).toHaveBeenCalledOnce();
    expect(b.request).toHaveBeenCalledTimes(1);
    const [url, subscribe] = b.request.mock.calls[0];
    expect(url).toBe("https://engine.test/project/v1/voice/call/subscribe");
    expect(subscribe.headers).toEqual({
      "Content-Type": "application/json",
      Authorization: "Bearer fixture-token",
    });
    expect(b.events.task).toHaveBeenCalledWith(
      task.text,
      subscribe.signal,
      undefined,
    );
    const bounded = "a".repeat(3999) + "🌍";
    approval.resolve(bounded + "extra");
    await flush();
    expect(b.request).toHaveBeenCalledTimes(2);
    const [replyUrl, reply] = b.request.mock.calls[1];
    expect(replyUrl).toBe("https://engine.test/project/v1/voice/call/reply");
    expect(reply).toEqual({
      ...subscribe,
      body: JSON.stringify({
        session: answer.session,
        id: task.id,
        text: bounded,
      }),
    });
    call.close();
    expect(subscribe.signal?.aborted).toBe(true);
  });

  it("binds only approved task replies to the matching one-use client message", async () => {
    const b = browser();
    b.events.task
      .mockResolvedValueOnce({
        text: "Approved response",
        clientMessageId: "client-1",
      })
      .mockResolvedValueOnce("declined")
      .mockResolvedValueOnce("automation_status");
    const call = b.start();
    b.send(answer, task);
    await flush();
    b.send({ ...task, id: "request-2" });
    await flush();
    b.send({ ...task, id: "request-3" });
    await flush();
    expect(
      b.request.mock.calls.slice(1).map(([, options]) => options.body),
    ).toEqual([
      JSON.stringify({
        session: answer.session,
        id: task.id,
        text: "Approved response",
        client_message_id: "client-1",
      }),
      JSON.stringify({
        session: answer.session,
        id: "request-2",
        text: "declined",
      }),
      JSON.stringify({
        session: answer.session,
        id: "request-3",
        text: "automation_status",
      }),
    ]);
    call.close();
  });

  it("aborts a pending task on terminal events and ignores queued events and late results", async () => {
    const b = browser();
    const approval = deferred<string>();
    b.events.task.mockReturnValue(approval.promise);
    b.start();
    b.send(answer, task, { type: "closed" }, caption);
    await flush();
    expect(b.events.task.mock.calls[0][1].aborted).toBe(true);
    approval.resolve("too late");
    await flush();
    expect(b.request).toHaveBeenCalledTimes(1);
    expect(b.events.transcript).not.toHaveBeenCalled();
    expect(b.events.disconnected).toHaveBeenCalledOnce();
  });

  it("tells voice the result is unavailable when the engine refuses an answer, and ends the call only if that is refused too", async () => {
    const b = browser();
    b.events.task.mockResolvedValue({
      text: "Superseded answer",
      clientMessageId: "client-1",
    });
    b.start();
    await b.connect();
    b.request.mockResolvedValueOnce(new Response(null, { status: 409 }));
    b.send(task);
    await flush();
    expect(
      b.request.mock.calls.slice(1).map(([, options]) => options.body),
    ).toEqual([
      JSON.stringify({
        session: answer.session,
        id: task.id,
        text: "Superseded answer",
        client_message_id: "client-1",
      }),
      JSON.stringify({
        session: answer.session,
        id: task.id,
        text: "unavailable",
      }),
    ]);
    expect(b.events.disconnected).not.toHaveBeenCalled();
    b.request
      .mockResolvedValueOnce(new Response(null, { status: 403 }))
      .mockResolvedValueOnce(new Response(null, { status: 409 }));
    b.send({ ...task, id: "request-2" });
    await flush();
    expect(b.request).toHaveBeenCalledTimes(5);
    expect(b.events.disconnected).toHaveBeenCalledExactlyOnceWith(
      "The chat changed or a voice call is already open.",
    );
  });

  it("tells voice the result is unavailable when the chat moved past the question it was about to ask", async () => {
    const b = browser();
    b.events.task.mockResolvedValue("question:ask");
    b.start();
    await b.connect();
    b.request.mockResolvedValueOnce(new Response(null, { status: 409 }));
    b.send(task);
    await flush();
    expect(
      b.request.mock.calls.slice(1).map(([, options]) => options.body),
    ).toEqual([
      JSON.stringify({
        session: answer.session,
        id: task.id,
        text: "question:ask",
      }),
      JSON.stringify({
        session: answer.session,
        id: task.id,
        text: "unavailable",
      }),
    ]);
    expect(b.events.disconnected).not.toHaveBeenCalled();
    b.events.task.mockResolvedValue("private");
    b.request.mockResolvedValueOnce(new Response(null, { status: 409 }));
    b.send({ ...task, id: "request-2" });
    await flush();
    expect(b.request).toHaveBeenCalledTimes(4);
    expect(b.events.disconnected).toHaveBeenCalledExactlyOnceWith(
      "The chat changed or a voice call is already open.",
    );
  });

  it("marks only the caller's replies, with the question voice asked, and drops malformed ones", async () => {
    const b = browser();
    b.start();
    await b.connect();
    const heard = { tool_call_id: "ask", asked_at_ms: 5 };
    b.send(
      { ...task, answer: true, question: heard },
      { ...task, id: "request-2", question: heard },
      { ...task, id: "request-3", answer: true },
    );
    await flush();
    expect(
      b.events.task.mock.calls.map(([text, , reply]) => [text, reply]),
    ).toEqual([
      [task.text, { question: heard }],
      [task.text, undefined],
      [task.text, { question: undefined }],
    ]);
    expect(b.events.disconnected).not.toHaveBeenCalled();
    b.send({ ...task, id: "request-4", answer: "yes" });
    await flush();
    expect(b.events.task).toHaveBeenCalledTimes(3);
    expect(b.events.disconnected).toHaveBeenCalledOnce();
  });

  it("does not retry a failed reply or disclose the failure payload", async () => {
    const b = browser();
    b.start();
    await b.connect();
    b.request.mockResolvedValueOnce(
      new Response("private detail", { status: 500 }),
    );
    b.send(task);
    await vi.advanceTimersByTimeAsync(31_000);
    expect(b.request).toHaveBeenCalledTimes(2);
    expect(b.events.disconnected).toHaveBeenCalledOnce();
    expect(b.events.disconnected.mock.calls[0][0]).not.toContain(
      "private detail",
    );
    expect(b.input.stop).toHaveBeenCalledOnce();
  });

  it.each(["denied", "granted"])(
    "ignores permission %s after close and releases a late microphone",
    async (decision) => {
      const b = browser();
      const permission = deferred<typeof b.mic>();
      b.getUserMedia.mockReturnValueOnce(permission.promise);
      const call = b.start();
      expect(b.getUserMedia).toHaveBeenCalledOnce();
      call.close();
      if (decision === "denied")
        permission.reject(new Error("private device detail"));
      else permission.resolve(b.mic);
      await flush();
      expect(b.input.stop).toHaveBeenCalledTimes(
        decision === "granted" ? 1 : 0,
      );
      expect(b.context.close).toHaveBeenCalledOnce();
      expect(b.createPeer).not.toHaveBeenCalled();
      expect(b.request).not.toHaveBeenCalled();
      expect(b.events.disconnected).not.toHaveBeenCalled();
    },
  );

  it("reports a safe microphone failure without attempting negotiation", async () => {
    const b = browser();
    b.getUserMedia.mockRejectedValueOnce(new Error("private device detail"));
    b.start();
    await flush();
    expect(b.events.disconnected).toHaveBeenCalledWith(
      expect.stringMatching(/microphone permissions/),
    );
    expect(b.events.disconnected.mock.calls[0][0]).not.toContain("private");
    expect(b.request).not.toHaveBeenCalled();
    expect(b.context.close).toHaveBeenCalledOnce();
  });

  it("fails asynchronously if WebRTC is unavailable without requesting permission", async () => {
    const b = browser();
    vi.stubGlobal("RTCPeerConnection", undefined);
    b.start();
    expect(b.events.disconnected).not.toHaveBeenCalled();
    await flush();
    expect(b.events.disconnected).toHaveBeenCalledWith(
      expect.stringContaining("WebRTC"),
    );
    expect(b.getUserMedia).not.toHaveBeenCalled();
  });

  it("times out incomplete gathering after permission without posting partial SDP", async () => {
    const b = browser();
    b.peer.iceGatheringState = "gathering";
    b.start();
    await flush();
    await vi.advanceTimersByTimeAsync(30_000);
    expect(b.events.disconnected).toHaveBeenCalledWith(
      expect.stringContaining("timed out"),
    );
    expect(b.request).not.toHaveBeenCalled();
    expect(b.peer.close).toHaveBeenCalledOnce();
    expect(b.input.stop).toHaveBeenCalledOnce();
  });

  it("ignores delayed negotiation, remote tracks and pending captions after hangup", async () => {
    const b = browser();
    const pending = deferred<undefined>();
    b.peer.setRemoteDescription.mockReturnValueOnce(pending.promise);
    const call = b.start();
    b.send(answer, caption, task);
    await flush();
    expect(b.peer.setRemoteDescription).toHaveBeenCalledOnce();
    call.close();
    pending.resolve(undefined);
    b.peer.ontrack({ track: b.output });
    await flush();
    expect(b.output.stop).toHaveBeenCalledOnce();
    expect(b.audio.play).not.toHaveBeenCalled();
    expect(b.events.transcript).not.toHaveBeenCalled();
    expect(b.events.task).not.toHaveBeenCalled();
    expect(b.events.disconnected).not.toHaveBeenCalled();
  });

  it("closes both tracks if playback is blocked", async () => {
    const b = browser();
    b.audio.play.mockRejectedValueOnce(new Error("sensitive failure"));
    b.start();
    await b.connect();
    expect(b.input.stop).toHaveBeenCalledOnce();
    expect(b.output.stop).toHaveBeenCalledOnce();
    expect(b.events.disconnected).toHaveBeenCalledWith(
      expect.stringContaining("Allow audio playback"),
    );
    expect(b.events.disconnected.mock.calls[0][0]).not.toContain("sensitive");
  });

  it.each(["failed", "disconnected", "closed"])(
    "closes the private stream on peer %s",
    async (state) => {
      const b = browser();
      b.start();
      await b.connect();
      b.peer.connectionState = state;
      b.peer.onconnectionstatechange();
      expect(b.request.mock.calls[0][1].signal?.aborted).toBe(true);
      expect(b.input.stop).toHaveBeenCalledOnce();
      expect(b.events.disconnected).toHaveBeenCalledOnce();
    },
  );

  it.each([
    [403, "host"],
    [409, "chat changed"],
  ] as const)(
    "maps HTTP %s without surfacing private server bodies",
    async (status, reason) => {
      const b = browser();
      b.request.mockResolvedValueOnce(new Response("private", { status }));
      b.start();
      await flush();
      expect(b.events.disconnected).toHaveBeenCalledWith(
        expect.stringContaining(reason),
      );
      expect(b.events.disconnected.mock.calls[0][0]).not.toContain("private");
      expect(b.input.stop).toHaveBeenCalledOnce();
    },
  );

  it("preserves only a bounded plain-text engine error", async () => {
    const b = browser();
    b.start();
    const message = "Sign in to Codex. " + "x".repeat(300);
    b.send({ type: "error", message });
    await flush();
    expect(b.events.disconnected).toHaveBeenCalledWith(message.slice(0, 240));
    expect(b.request.mock.calls[0][1].signal?.aborted).toBe(true);
  });

  it("keeps the original engine credentials and chat when permission resolves late", async () => {
    const b = browser();
    const engine = { lspUrl: "https://one.test", apiKey: "first" };
    const chat = { ...target };
    const call = startVoiceTransport(engine, b.events, chat);
    engine.lspUrl = "https://two.test";
    engine.apiKey = "another";
    chat.chatId = "another";
    chat.revision = "another";
    b.send(answer, task);
    await flush();
    expect(b.request.mock.calls.map(([url]) => url)).toEqual([
      "https://one.test/v1/voice/call/subscribe",
      "https://one.test/v1/voice/call/reply",
    ]);
    for (const [, init] of b.request.mock.calls) {
      expect(init.headers).toMatchObject({ Authorization: "Bearer first" });
    }
    expect(b.request.mock.calls[0][1].body).toBe(
      JSON.stringify({
        sdp: "gathered-sdp",
        chat_id: target.chatId,
        settings_revision: target.revision,
      }),
    );
    call.close();
  });

  it("cancels malformed signaling and redacts browser SDP exceptions", async () => {
    const b = browser();
    b.peer.setRemoteDescription.mockRejectedValueOnce(
      new Error("private SDP data"),
    );
    b.start();
    b.send(answer, task);
    await flush();
    expect(b.events.task).not.toHaveBeenCalled();
    expect(b.events.disconnected).toHaveBeenCalledOnce();
    expect(b.events.disconnected.mock.calls[0][0]).not.toContain("private");
    expect(b.cancel).toHaveBeenCalledOnce();
    expect(b.input.stop).toHaveBeenCalledOnce();
  });

  it("rejects tasks before an answer without acting or echoing invalid data", async () => {
    const b = browser();
    b.start();
    b.send(task, answer, caption);
    await flush();
    expect(b.events.task).not.toHaveBeenCalled();
    expect(b.events.transcript).not.toHaveBeenCalled();
    expect(b.events.disconnected).toHaveBeenCalledOnce();
    expect(b.events.disconnected.mock.calls[0][0]).not.toContain(task.text);
  });
});
