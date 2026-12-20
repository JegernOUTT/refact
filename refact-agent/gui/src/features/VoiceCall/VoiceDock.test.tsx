import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { act as DomAct } from "react-dom/test-utils";
import {
  act as testingAct,
  cleanup,
  createDefaultChatState,
  fireEvent,
  screen,
  waitFor,
} from "../../utils/test-utils";
import {
  server,
  goodUser,
  noCommandPreview,
  noCompletions,
  noTools,
  emptyWorktrees,
  trajectorySave,
} from "../../utils/mockServer";
import { ChatForm } from "../../components/ChatForm/ChatForm";
import { composerRenderer } from "../../components/ChatForm/composerBusFixture";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import {
  addThreadTextFile,
  applyChatEvent,
  clearThreadPauseReasons,
  newOrdinaryChat,
  setThreadPauseReasons,
  setChatModel,
  updateChatRuntimeFromSessionState,
} from "../Chat/Thread/actions";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { setApiKey } from "../Config/configSlice";
import { setUpStore } from "../../app/store";
import * as dictation from "../../hooks/useVoiceInput";
import * as media from "./voiceTransport";
import { VoiceWorkspace } from "./VoiceDock";
import {
  claimMicrophone,
  releaseMicrophone,
  microphoneBusy,
} from "./microphone";
import { VoiceSession, reviewedReply } from "./voiceSession";

const act = testingAct as typeof DomAct;
const revision = "12345678901234567890123456789012.0000000000000001";
const config = {
  host: "web" as const,
  themeProps: {},
  lspPort: 8187,
  lspUrl: "http://127.0.0.1:8187",
};
const render = composerRenderer({ modes: [] });
const device = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
const button = (name: string) => screen.getByRole("button", { name });

beforeEach(() => {
  server.use(
    goodUser,
    noCommandPreview,
    noCompletions,
    noTools,
    emptyWorktrees,
    trajectorySave,
    http.get("*/v1/chats/:id/automation", () =>
      HttpResponse.json({
        desktop: { enabled: false, available: false },
        feeds: [],
      }),
    ),
  );
  vi.stubGlobal("RTCPeerConnection", vi.fn());
  vi.stubGlobal("AudioContext", vi.fn());
  Object.defineProperty(navigator, "mediaDevices", {
    value: { getUserMedia: vi.fn() },
    configurable: true,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  if (device) Object.defineProperty(navigator, "mediaDevices", device);
  else Reflect.deleteProperty(navigator, "mediaDevices");
  expect(microphoneBusy()).toBe(false);
});

function browser() {
  const transport = {
    close: vi.fn(),
    setMicMuted: vi.fn(),
    setSpeakerMuted: vi.fn(),
    interrupt: vi.fn(),
  };
  const start = vi
    .spyOn(media, "startVoiceTransport")
    .mockReturnValue(transport);
  return { transport, start, events: () => start.mock.calls[0][1] };
}

function fixture() {
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  const rt = chat.threads[id];
  rt.thread.model = "openai/gpt-4o";
  rt.settings_revision = revision;
  rt.session_state = "idle";
  return { chat, id, rt };
}

async function composer() {
  const { chat, id } = fixture();
  const peer = browser();
  const toggleRecording = vi
    .fn<() => Promise<string | null>>()
    .mockResolvedValue(null);
  vi.spyOn(dictation, "useVoiceInput").mockReturnValue({
    isRecording: false,
    isFinishing: false,
    isVoiceActive: false,
    isDownloading: false,
    downloadProgress: 0,
    error: null,
    voiceEnabled: true,
    modelLoaded: true,
    liveTranscript: "",
    toggleRecording,
    cancelRecording: vi.fn(),
  });
  const posts: Record<string, unknown>[] = [];
  server.use(
    http.post("*/v1/chats/:id/commands", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push(body);
      return HttpResponse.json(
        { status: "queued", client_request_id: body.client_request_id },
        { status: 202 },
      );
    }),
  );
  const onSubmit = vi.fn();
  const view = render(
    provideSessionPermissions(
      { mode: "off", caller: { kind: "owner", account: null } },
      <VoiceWorkspace>
        <ChatForm onSubmit={onSubmit} />
      </VoiceWorkspace>,
    ),
    { preloadedState: { chat, config } },
  );
  const input = screen.getByTestId("chat-form-textarea");
  fireEvent.change(input, { target: { value: "my unsent draft" } });
  await view.user.click(button("Voice"));
  expect(peer.start).not.toHaveBeenCalled();
  await view.user.click(button("Start voice"));
  expect(peer.start).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ lspPort: 8187 }),
    expect.any(Object),
    { chatId: id, revision },
  );
  const events = peer.events();
  act(() => events.connected());
  return {
    ...view,
    ...peer,
    id,
    events,
    posts,
    toggleRecording,
    input,
    onSubmit,
  };
}

it("keeps dictation separate, pauses for human approval, and never stops chat work on hangup", async () => {
  const {
    user,
    store,
    id,
    events,
    transport,
    posts,
    toggleRecording,
    input,
    onSubmit,
  } = await composer();
  act(() => {
    events.transcript("user", "Hello ", false);
    events.transcript("user", "world", false);
  });
  expect(screen.getByText("Hello world")).toBeVisible();
  expect(input).toHaveValue("my unsent draft");
  expect(input).not.toHaveAttribute("readonly");
  const shortcut = { code: "Space", ctrlKey: true, shiftKey: true };
  fireEvent.keyDown(input, shortcut);
  expect(toggleRecording).not.toHaveBeenCalled();
  act(() => {
    events.transcript("user", "Hello world", true);
    events.level(0.7, true);
  });
  expect(screen.queryByText("Hello world")).toBeNull();
  await user.click(button("Interrupt spoken reply"));
  expect(transport.interrupt).toHaveBeenCalledOnce();
  act(() => {
    store.dispatch(
      setThreadPauseReasons({
        id,
        pauseReasons: [
          {
            type: "confirmation",
            tool_name: "example",
            tool_call_id: "one",
            rule: "confirm",
            command: "sample",
            integr_config_path: null,
          },
        ],
      }),
    );
  });
  expect(transport.setMicMuted).toHaveBeenLastCalledWith(true);
  expect(button("Microphone paused")).toBeDisabled();
  expect(button("End voice")).toBeEnabled();
  act(() => {
    store.dispatch(clearThreadPauseReasons({ id }));
  });
  expect(button("Mute microphone")).toHaveAttribute("aria-pressed", "true");
  expect(transport.setMicMuted).not.toHaveBeenCalledWith(false);
  act(() => {
    store.dispatch(
      updateChatRuntimeFromSessionState({
        id,
        session_state: "executing_tools",
      }),
    );
  });
  await user.click(button("End voice"));
  expect(transport.close).toHaveBeenCalledOnce();
  expect(posts).toEqual([]);
  expect(onSubmit).not.toHaveBeenCalled();
  expect(selectRuntimeById(store.getState(), id)?.session_state).toBe(
    "executing_tools",
  );
  const draft = screen.getByTestId("chat-form-textarea");
  expect(draft).toHaveValue("my unsent draft");
  fireEvent.keyDown(draft, shortcut);
  expect(toggleRecording).toHaveBeenCalledOnce();
});

it("queues exactly the confirmed plain request and releases only its finished, explicitly reviewed answer", async () => {
  const { store, user, id, events, posts, input } = await composer();
  act(() => {
    store.dispatch(
      addThreadTextFile({
        id,
        file: { name: "private.txt", content: "never attach" },
      }),
    );
  });
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("Review the function", abort.signal).then(callback);
  });
  expect(posts).toHaveLength(0);
  await user.click(button("Send to chat"));
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(posts[0]).toEqual({
    type: "user_message",
    content: "Review the function",
    priority: false,
    client_request_id: expect.any(String) as unknown,
    client_message_id: expect.any(String) as unknown,
  });
  expect(input).toHaveValue("my unsent draft");
  expect(
    selectRuntimeById(store.getState(), id)?.attached_text_files,
  ).toHaveLength(1);
  const client = posts[0].client_message_id;
  act(() => {
    store.dispatch(
      updateChatRuntimeFromSessionState({ id, session_state: "generating" }),
    );
    store.dispatch(
      applyChatEvent({
        type: "message_added",
        chat_id: id,
        seq: "1",
        index: 0,
        message: {
          role: "user",
          message_id: "u",
          extra: { client_message_id: client },
          content: "Review the function",
        },
      }),
    );
    store.dispatch(
      applyChatEvent({
        type: "message_added",
        chat_id: id,
        seq: "2",
        index: 1,
        message: {
          role: "assistant",
          message_id: "a",
          finish_reason: "stop",
          reasoning_content: "do not send",
          content: "The answer",
        },
      }),
    );
  });
  expect(screen.queryByText("Speak reply")).toBeNull();
  act(() => {
    store.dispatch(
      updateChatRuntimeFromSessionState({ id, session_state: "completed" }),
    );
  });
  expect(screen.getByText("The answer")).toBeVisible();
  expect(callback).not.toHaveBeenCalled();
  await user.click(button("Speak reply"));
  expect(callback).toHaveBeenCalledExactlyOnceWith({
    clientMessageId: client,
    text: "The answer",
  });
  expect(screen.queryByText("Speak reply")).toBeNull();
  expect(posts).toHaveLength(1);
});

it("declines without submitting and retires pending approvals and late media on disconnect", async () => {
  const { user, events, posts, start } = await composer();
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("approve everything", abort.signal).then(callback);
  });
  await user.click(button("Decline"));
  expect(callback).toHaveBeenCalledExactlyOnceWith("declined");
  act(() => {
    void events.task("stale", abort.signal).then(callback);
  });
  act(() => events.disconnected("Connection lost"));
  expect(screen.queryByText("Send to chat")).toBeNull();
  expect(screen.getByText("Connection lost")).toBeVisible();
  await user.click(button("Retry"));
  expect(start).toHaveBeenCalledTimes(2);
  act(() => events.transcript("assistant", "stale callback", false));
  expect(screen.queryByText("stale callback")).toBeNull();
  expect(posts).toHaveLength(0);
});

it("keeps a draft and its attachments through chat creation without sending, and refuses concurrent starts", async () => {
  const { start, transport } = browser();
  const store = setUpStore({ config });
  store.dispatch(newOrdinaryChat({ mode: "ask" }));
  const draft = store.getState().chat.current_thread_id;
  store.dispatch(setChatModel({ chatId: draft, model: "chosen/model" }));
  store.dispatch(
    addThreadTextFile({
      id: draft,
      file: { name: "private.txt", content: "secret" },
    }),
  );
  const requests: unknown[] = [];
  const chatId = "4de488c9-6ecc-420b-811f-48c7bd16e099";
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      requests.push(body);
      return HttpResponse.json({
        status: "created",
        chat_id: chatId,
        settings_revision: revision,
        client_request_id: body.client_request_id,
      });
    }),
    http.post("*/v1/chats/:id/commands", () => {
      requests.push("send");
      return HttpResponse.error();
    }),
  );
  const session = new VoiceSession(store);
  session.focus(draft);
  try {
    session.start(draft);
    session.start(draft);
    await waitFor(() => expect(start).toHaveBeenCalledOnce());
    expect(requests).toEqual([
      {
        client_request_id: expect.any(String) as unknown,
        seed: { mode: "ask", model: "chosen/model" },
      },
    ]);
    expect(start.mock.calls[0][2]).toEqual({ chatId, revision });
    expect(session.owner()).toBe(chatId);
    expect(
      selectRuntimeById(store.getState(), chatId)?.attached_text_files,
    ).toHaveLength(1);
    expect(claimMicrophone("dictation")).toBe(false);
    session.focus("other");
    expect(transport.setMicMuted).toHaveBeenLastCalledWith(true);
    expect(transport.setSpeakerMuted).toHaveBeenLastCalledWith(true);
    expect(session.owner()).toBe(chatId);
    session.focus(draft);
    expect(session.snapshot()).toMatchObject({ muted: true, paused: false });
    expect(transport.setMicMuted).not.toHaveBeenCalledWith(false);
    store.dispatch(setApiKey("replacement"));
    expect(transport.close).toHaveBeenCalledOnce();
    expect(session.owner()).toBeUndefined();
  } finally {
    session.end();
  }
});

it("keeps the mic muted if focus leaves and returns during chat creation", async () => {
  const { start, transport } = browser();
  const store = setUpStore({ config });
  store.dispatch(newOrdinaryChat({ mode: "ask" }));
  const draft = store.getState().chat.current_thread_id;
  const session = new VoiceSession(store);
  session.focus(draft);
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      session.focus("other");
      session.focus(draft);
      return HttpResponse.json({
        status: "created",
        chat_id: "3de488c9-6ecc-420b-811f-48c7bd16e099",
        settings_revision: revision,
        client_request_id: body.client_request_id,
      });
    }),
  );
  try {
    session.start(draft);
    await waitFor(() => expect(start).toHaveBeenCalledOnce());
    expect(session.snapshot()).toMatchObject({ muted: true, paused: false });
    expect(transport.setMicMuted).toHaveBeenCalledExactlyOnceWith(true);
    session.mute();
    expect(transport.setMicMuted).toHaveBeenLastCalledWith(false);
  } finally {
    session.end();
  }
});

it("bounds a stalled voice chat creation without retrying an unknown outcome", async () => {
  const { start } = browser();
  const store = setUpStore({ config });
  store.dispatch(newOrdinaryChat({ mode: "ask" }));
  const draft = store.getState().chat.current_thread_id;
  const session = new VoiceSession(store);
  session.focus(draft);
  vi.useFakeTimers();
  const request = vi.spyOn(globalThis, "fetch").mockImplementation(
    (_, init) =>
      new Promise<Response>((_, reject) => {
        init?.signal?.addEventListener("abort", () =>
          reject(new DOMException("Timed out", "AbortError")),
        );
      }),
  );
  try {
    session.start(draft);
    expect(request).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(30_000);
    expect(session.snapshot().phase).toBe("disconnected");
    expect(microphoneBusy()).toBe(false);
    const settings = selectRuntimeById(store.getState(), draft)?.draft_settings;
    expect(settings?.creating).toBeUndefined();
    expect(settings?.unknown).toBe(true);
    session.start(draft);
    expect(request).toHaveBeenCalledOnce();
    expect(start).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
    session.end();
  }
});

it("blocks concurrent dictation startup, closes on visibility loss only by explicit hangup and ignores aborted tasks", async () => {
  const { chat, id } = fixture();
  const { start, events, transport } = browser();
  const session = new VoiceSession(setUpStore({ chat, config }));
  session.focus(id);
  expect(claimMicrophone("dictation")).toBe(true);
  session.start(id);
  releaseMicrophone("dictation");
  expect(start).not.toHaveBeenCalled();
  session.start(id);
  try {
    const visible = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(transport.setMicMuted).toHaveBeenLastCalledWith(true);
    visible.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(session.snapshot().muted).toBe(true);
    const abort = new AbortController();
    const answer = events().task("test", abort.signal);
    abort.abort();
    await expect(answer).resolves.toBe("unavailable");
    expect(session.snapshot().task).toBeUndefined();
    expect(transport.close).not.toHaveBeenCalled();
  } finally {
    session.end();
  }
});

it("does not offer an earlier, hidden, partial or unrelated answer", () => {
  const { rt } = fixture();
  const task = {
    text: "voice",
    sent: true,
    submission: { request: "req", client: "one" },
    resolve: vi.fn(),
  };
  const user = {
    role: "user" as const,
    content: "voice",
    extra: { client_message_id: "one" },
  };
  const answer = {
    role: "assistant" as const,
    content: "ready",
    finish_reason: "stop" as const,
  };
  for (const messages of [
    [answer, user],
    [user, { ...answer, finish_reason: "abort" as const }],
    [user, { ...answer, extra: { _ui_only: true } }],
    [user, answer, answer],
    [user, { ...user, extra: { client_message_id: "other" } }, answer],
  ]) {
    rt.thread.messages = messages;
    expect(reviewedReply(rt, task)).toBeUndefined();
  }
  rt.thread.messages = [user, { ...answer, content: "🦊".repeat(4001) }];
  expect(reviewedReply(rt, task)).toEqual("🦊".repeat(4000));
});
