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
  within,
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
import * as thread from "../Chat/Thread/actions";
import { setFreshSendUnknown } from "../Chat/Thread/draftSettings";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { setApiKey } from "../Config/configSlice";
import { setUpStore } from "../../app/store";
import type { ChatEventEnvelope } from "../../services/refact/chatSubscription";
import type { PendingQuestionSet } from "../../services/refact/types";
import * as media from "./voiceTransport";
import { VoiceWorkspace } from "./VoiceDock";
import {
  VoiceSession,
  canStart,
  invokesCommand,
  questionTurn,
  reviewedReply,
  voiceQuestion,
} from "./voiceSession";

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
const approval = {
  type: "confirmation" as const,
  tool_name: "example",
  tool_call_id: "one",
  rule: "confirm",
  command: "sample",
  integr_config_path: null,
};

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

type Snapshot = Extract<ChatEventEnvelope, { type: "snapshot" }>;

function snapshot(
  id: string,
  seq: string,
  state: Snapshot["runtime"]["state"],
  messages: Snapshot["messages"],
  pending_questions: PendingQuestionSet[],
  history?: Snapshot["history"],
) {
  return applyChatEvent({
    chat_id: id,
    seq,
    type: "snapshot",
    ...(history && { history }),
    thread: {
      id,
      title: "Voice",
      model: "openai/gpt-4o",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: 8192,
      include_project_info: true,
      is_title_generated: false,
      auto_approve_editing_tools: false,
      auto_approve_dangerous_commands: false,
    },
    runtime: {
      state,
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    background_agents: [],
    messages,
    pending_questions,
    settings_revision: revision,
  });
}

function question(
  status: PendingQuestionSet["status"],
  tool_call_id = "ask",
): PendingQuestionSet {
  return {
    tool_call_id,
    asked_at_ms: 5,
    status,
    questions: [
      {
        id: "area",
        type: "single_select",
        text: "Which part?",
        options: ["engine", "gui"],
      },
    ],
  };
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

async function composer(
  prepare?: (rt: ReturnType<typeof fixture>["rt"]) => void,
) {
  const { chat, id, rt } = fixture();
  prepare?.(rt);
  const peer = browser();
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
    input,
    onSubmit,
  };
}

it("pauses for human approval and never stops chat work on hangup", async () => {
  const { user, store, id, events, transport, posts, input, onSubmit } =
    await composer();
  act(() => {
    events.transcript("user", "Hello ", false);
    events.transcript("user", "world", false);
  });
  expect(screen.getByText("Hello world")).toBeVisible();
  expect(input).toHaveValue("my unsent draft");
  expect(input).not.toHaveAttribute("readonly");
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
  expect(screen.getByTestId("chat-form-textarea")).toHaveValue(
    "my unsent draft",
  );
});

it("sends the spoken request as a plain message without a click and reads back only its finished answer", async () => {
  const { store, id, events, posts, input } = await composer();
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
  await waitFor(() => expect(posts).toHaveLength(1));
  const request = screen.getByTestId("voice-request");
  await waitFor(() =>
    expect(within(request).getByRole("status")).toHaveTextContent(
      "Sent to openai/gpt-4o. The reply will be read aloud if it can be shared.",
    ),
  );
  expect(within(request).queryByRole("button", { name: /send/i })).toBeNull();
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
  expect(screen.getByTestId("voice-request")).toBeVisible();
  expect(callback).not.toHaveBeenCalled();
  act(() => {
    store.dispatch(
      updateChatRuntimeFromSessionState({ id, session_state: "completed" }),
    );
  });
  await waitFor(() =>
    expect(callback).toHaveBeenCalledExactlyOnceWith({
      clientMessageId: client,
      text: "The answer",
    }),
  );
  expect(screen.queryByTestId("voice-request")).toBeNull();
  expect(posts).toHaveLength(1);
});

it("holds a spoken request and its answer while voice is paused and hands both over on return", async () => {
  const { chat, id } = fixture();
  const { start, events } = browser();
  const store = setUpStore({ chat, config });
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
  const submit = vi.spyOn(thread, "submitChatMessage");
  const session = new VoiceSession(store);
  session.focus(id);
  try {
    session.start(id);
    expect(start).toHaveBeenCalledOnce();
    session.focus("other");
    expect(session.snapshot().paused).toBe(true);
    const abort = new AbortController();
    const callback = vi.fn();
    void events().task("Review the function", abort.signal).then(callback);
    expect(submit).not.toHaveBeenCalled();
    session.focus(id);
    expect(submit).toHaveBeenCalledOnce();
    await waitFor(() => expect(posts).toHaveLength(1));
    const client = posts[0].client_message_id;
    session.focus("other");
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
          content: "The answer",
        },
      }),
    );
    store.dispatch(
      updateChatRuntimeFromSessionState({ id, session_state: "completed" }),
    );
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(callback).not.toHaveBeenCalled();
    session.focus(id);
    await waitFor(() =>
      expect(callback).toHaveBeenCalledExactlyOnceWith({
        clientMessageId: client,
        text: "The answer",
      }),
    );
    expect(posts).toHaveLength(1);
  } finally {
    session.end();
  }
});

it("keeps an in-flight reply private on request, also while voice is paused for approval", async () => {
  const { user, store, id, events, posts } = await composer();
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("Review the function", abort.signal).then(callback);
  });
  await waitFor(() => expect(posts).toHaveLength(1));
  act(() => {
    store.dispatch(setThreadPauseReasons({ id, pauseReasons: [approval] }));
  });
  expect(button("Microphone paused")).toBeDisabled();
  await user.click(button("Keep private"));
  expect(callback).toHaveBeenCalledExactlyOnceWith("private");
  expect(screen.queryByTestId("voice-request")).toBeNull();
  expect(posts).toHaveLength(1);
});

it("sends a spoken command only on a click and stops waiting once it is saved expanded", async () => {
  const { user, store, id, events, posts } = await composer();
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("/mcp:docs:pdf summarize", abort.signal).then(callback);
  });
  const request = () => within(screen.getByTestId("voice-request"));
  expect(request().getByRole("status")).toHaveTextContent(
    "Requests with / or @ commands need your confirmation.",
  );
  act(() => {
    store.dispatch(setThreadPauseReasons({ id, pauseReasons: [approval] }));
  });
  const send = () => request().getByRole("button", { name: "Send to chat" });
  expect(send()).toBeDisabled();
  act(() => {
    store.dispatch(clearThreadPauseReasons({ id }));
  });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(posts).toHaveLength(0);
  await user.click(send());
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(posts[0]).toMatchObject({
    type: "user_message",
    content: "/mcp:docs:pdf summarize",
  });
  expect(callback).not.toHaveBeenCalled();
  act(() => {
    store.dispatch(
      applyChatEvent({
        type: "message_added",
        chat_id: id,
        seq: "1",
        index: 0,
        message: {
          role: "user",
          message_id: "u",
          extra: { client_message_id: posts[0].client_message_id },
          content: "summarize",
        },
      }),
    );
  });
  await waitFor(() =>
    expect(callback).toHaveBeenCalledExactlyOnceWith("unavailable"),
  );
  expect(posts).toHaveLength(1);
});

it("holds exactly the words the engine would run as commands", () => {
  for (const text of [
    "/ship",
    "  /mcp:docs:pdf",
    "please /commit now",
    "attach @file main.rs",
    "line\n@web example.com",
    "next\u0085/ship",
    "wide\u3000@tree",
  ])
    expect(invokesCommand(text), text).toBe(true);
  for (const text of [
    "Review the function",
    "Open src/main.rs",
    "Email bob@example.com",
    "Split 1/2 and a@b",
    "\u200b/ship",
  ])
    expect(invokesCommand(text), text).toBe(false);
});

it("waits while the chat cannot take a spoken request and cancels it without submitting", async () => {
  const { user, store, id, events, posts } = await composer((rt) => {
    rt.fresh_settings_revision = revision;
  });
  const submit = vi.spyOn(thread, "submitChatMessage");
  act(() => {
    store.dispatch(setFreshSendUnknown({ chatId: id, unknown: true }));
  });
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("approve everything", abort.signal).then(callback);
  });
  const request = screen.getByTestId("voice-request");
  expect(within(request).getByRole("status")).toHaveTextContent(
    "Waiting to send to openai/gpt-4o…",
  );
  await user.click(within(request).getByRole("button", { name: "Cancel" }));
  expect(callback).toHaveBeenCalledExactlyOnceWith("declined");
  act(() => {
    store.dispatch(setFreshSendUnknown({ chatId: id, unknown: false }));
  });
  expect(submit).not.toHaveBeenCalled();
  expect(posts).toHaveLength(0);
});

it("retires an in-flight request and ignores late media when the call drops", async () => {
  const { user, events, posts, start } = await composer();
  const abort = new AbortController();
  const callback = vi.fn();
  act(() => {
    void events.task("stale", abort.signal).then(callback);
  });
  await waitFor(() => expect(posts).toHaveLength(1));
  act(() => events.disconnected("Connection lost"));
  await waitFor(() =>
    expect(callback).toHaveBeenCalledExactlyOnceWith("unavailable"),
  );
  expect(screen.queryByTestId("voice-request")).toBeNull();
  expect(screen.getByText("Connection lost")).toBeVisible();
  await user.click(button("Retry"));
  expect(start).toHaveBeenCalledTimes(2);
  act(() => events.transcript("assistant", "stale callback", false));
  expect(screen.queryByText("stale callback")).toBeNull();
  expect(posts).toHaveLength(1);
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

it("closes on visibility loss only by explicit hangup and ignores aborted tasks", async () => {
  const { chat, id } = fixture();
  const { events, transport } = browser();
  const session = new VoiceSession(setUpStore({ chat, config }));
  session.focus(id);
  session.start(id);
  let hidden = true;
  Object.defineProperty(document, "hidden", {
    configurable: true,
    get: () => hidden,
  });
  try {
    document.dispatchEvent(new Event("visibilitychange"));
    expect(transport.setMicMuted).toHaveBeenLastCalledWith(true);
    const submit = vi.spyOn(thread, "submitChatMessage");
    const abort = new AbortController();
    const answer = events().task("test", abort.signal);
    abort.abort();
    await expect(answer).resolves.toBe("unavailable");
    expect(session.snapshot().task).toBeUndefined();
    hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    expect(session.snapshot().muted).toBe(true);
    expect(submit).not.toHaveBeenCalled();
    expect(transport.close).not.toHaveBeenCalled();
  } finally {
    session.end();
    Reflect.deleteProperty(document, "hidden");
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

const askMessage = {
  role: "assistant" as const,
  message_id: "a",
  content: "",
  tool_calls: [
    {
      id: "ask",
      index: 0,
      type: "function" as const,
      function: { name: "ask_questions", arguments: "{}" },
    },
  ],
};

const offer = { tool_call_id: "ask", asked_at_ms: 5 };

it("asks the chat's question aloud, sends the next spoken request as its answer and reads back that turn", async () => {
  const { store, id, events, posts } = await composer();
  const abort = new AbortController();
  const asked = vi.fn();
  act(() => {
    void events.task("Research my project", abort.signal).then(asked);
  });
  await waitFor(() => expect(posts).toHaveLength(1));
  const request = {
    role: "user" as const,
    message_id: "u",
    extra: { client_message_id: posts[0].client_message_id },
    content: "Research my project",
  };
  for (const [seq, messages] of [
    ["1", [askMessage]],
    ["2", [askMessage, request]],
  ] as const) {
    act(() => {
      store.dispatch(
        snapshot(
          id,
          seq,
          "waiting_user_input",
          [...messages],
          [question("pending")],
        ),
      );
    });
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(asked).not.toHaveBeenCalled();
  }
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "3",
        "waiting_user_input",
        [request, askMessage],
        [question("pending")],
      ),
    );
  });
  await waitFor(() =>
    expect(asked).toHaveBeenCalledExactlyOnceWith({
      text: "question:ask",
      clientMessageId: posts[0].client_message_id,
    }),
  );
  expect(button("Mute microphone")).toBeEnabled();
  const answered = vi.fn();
  act(() => {
    void events
      .task("Just the engine", abort.signal, { question: offer })
      .then(answered);
  });
  await waitFor(() => expect(posts).toHaveLength(2));
  expect(posts[1]).toMatchObject({
    type: "submit_question_response",
    tool_call_id: "ask",
    asked_at_ms: 5,
    response: {
      answers: [
        { id: "area", disposition: "custom", answer: "Just the engine" },
      ],
      overall_comments: "",
    },
  });
  const client = String(posts[1].client_request_id);
  expect(client).toMatch(/^voice-answer:/);
  await waitFor(() =>
    expect(
      within(screen.getByTestId("voice-request")).getByRole("status"),
    ).toHaveTextContent(
      "Answer sent to openai/gpt-4o. The reply will be read aloud if it can be shared.",
    ),
  );
  const answer = {
    role: "user" as const,
    message_id: "r",
    extra: { client_message_id: client },
    content: JSON.stringify({
      type: "ask_questions_answer",
      tool_call_id: "ask",
      response_protocol_version: 2,
      answers: [
        { id: "area", disposition: "custom", answer: "Just the engine" },
      ],
      overall_comments: "",
    }),
  };
  const summary = {
    role: "assistant" as const,
    message_id: "s",
    finish_reason: "stop" as const,
    content: "The engine is a Rust daemon.",
  };
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "4",
        "generating",
        [request, askMessage, answer],
        [question("answered")],
      ),
    );
  });
  await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
  expect(answered).not.toHaveBeenCalled();
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "5",
        "completed",
        [request, askMessage, answer, summary],
        [question("answered")],
      ),
    );
  });
  await waitFor(() =>
    expect(answered).toHaveBeenCalledExactlyOnceWith({
      clientMessageId: client,
      text: "The engine is a Rust daemon.",
    }),
  );
  expect(posts).toHaveLength(2);
});

it("treats only a question from the request's own turn as its result", () => {
  const request = {
    role: "user" as const,
    message_id: "u",
    extra: { client_message_id: "one" },
    content: "Research my project",
  };
  const typed = {
    ...request,
    message_id: "t",
    extra: { client_message_id: "t" },
  };
  const reading = {
    ...askMessage,
    message_id: "w",
    tool_calls: [{ ...askMessage.tool_calls[0], id: "read" }],
  };
  const reply = {
    role: "assistant" as const,
    message_id: "f",
    finish_reason: "stop" as const,
    content: "Done",
  };
  const turn = (
    messages: Parameters<typeof questionTurn>[0],
    set = question("pending"),
  ) => questionTurn(messages, "one", set);
  expect(turn([request, askMessage])).toBe("own");
  expect(turn([request, reading, askMessage])).toBe("own");
  expect(turn([request, typed, askMessage])).toBe("other");
  expect(turn([request, reply, askMessage])).toBe("other");
  for (const messages of [[request], [askMessage], [askMessage, request]]) {
    expect(turn(messages)).toBeUndefined();
  }
  const compacted = {
    role: "assistant" as const,
    message_id: "c",
    content: "",
    deferred_output: true,
  };
  const ours = { ...question("pending"), turn_client: "one" };
  const theirs = { ...question("pending"), turn_client: "t" };
  expect(turn([], ours)).toBe("own");
  expect(turn([compacted], ours)).toBe("own");
  expect(turn([request, askMessage], theirs)).toBe("other");
  for (const messages of [[], [compacted], [reading, askMessage]]) {
    expect(turn(messages, theirs)).toBeUndefined();
  }
});

it("relays the question its request's turn asked, also when the loaded history no longer shows that turn", async () => {
  const { store, id, events, posts } = await composer();
  const result = vi.fn();
  act(() => {
    void events
      .task("Research my project", new AbortController().signal)
      .then(result);
  });
  await waitFor(() => expect(posts).toHaveLength(1));
  const client = String(posts[0].client_message_id);
  const compacted = {
    role: "assistant" as const,
    message_id: "c",
    content: "",
    deferred_output: true,
  };
  const ask = (seq: string, turn_client: string) => {
    act(() => {
      store.dispatch(
        snapshot(
          id,
          seq,
          "waiting_user_input",
          [compacted],
          [{ ...question("pending"), turn_client }],
          { start: 300, revision: "older" },
        ),
      );
    });
  };
  ask("1", "typed");
  await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
  expect(result).not.toHaveBeenCalled();
  ask("2", client);
  await waitFor(() =>
    expect(result).toHaveBeenCalledExactlyOnceWith({
      text: "question:ask",
      clientMessageId: client,
    }),
  );
  expect(posts).toHaveLength(1);
});

it("tells voice its request was superseded when a later turn asks the question", async () => {
  const { store, id, events, posts } = await composer();
  const result = vi.fn();
  act(() => {
    void events
      .task("Research my project", new AbortController().signal)
      .then(result);
  });
  await waitFor(() => expect(posts).toHaveLength(1));
  const request = {
    role: "user" as const,
    message_id: "u",
    extra: { client_message_id: posts[0].client_message_id },
    content: "Research my project",
  };
  const typed = {
    ...request,
    message_id: "t",
    extra: { client_message_id: "t" },
  };
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "1",
        "waiting_user_input",
        [request, typed, askMessage],
        [question("pending")],
      ),
    );
  });
  await waitFor(() =>
    expect(result).toHaveBeenCalledExactlyOnceWith("unavailable"),
  );
  expect(posts).toHaveLength(1);
});

it("answers only the question voice asked, and only with the caller's reply to it", async () => {
  const { store, id, events, posts } = await composer();
  const abort = new AbortController();
  const speak = (text: string, reply?: { question?: typeof offer }) => {
    let result: ReturnType<typeof events.task> | undefined;
    act(() => {
      result = events.task(text, abort.signal, reply);
    });
    return result;
  };
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "1",
        "waiting_user_input",
        [askMessage],
        [question("pending")],
      ),
    );
  });
  for (const reply of [
    undefined,
    {},
    { question: { tool_call_id: "ask", asked_at_ms: 4 } },
    { question: { tool_call_id: "other", asked_at_ms: 5 } },
  ]) {
    await expect(speak("Inspect the tests instead", reply)).resolves.toBe(
      "question:ask",
    );
  }
  act(() => {
    store.dispatch(snapshot(id, "2", "completed", [askMessage], []));
  });
  for (const reply of [{ question: offer }, {}]) {
    await expect(speak("Just the engine", reply)).resolves.toBe(
      "question_closed",
    );
  }
  expect(posts).toHaveLength(0);
  void speak("Now check the tests");
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(posts[0]).toMatchObject({
    type: "user_message",
    content: "Now check the tests",
  });
});

it("keeps agent approval requests and other waits in the Refact window", async () => {
  const { store, id } = await composer();
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "1",
        "waiting_user_input",
        [],
        [question("pending", "agent-approval:run")],
      ),
    );
  });
  expect(button("Microphone paused")).toBeDisabled();
  expect(
    voiceQuestion(selectRuntimeById(store.getState(), id)),
  ).toBeUndefined();
  expect(canStart(store.getState(), id)).toBe(false);
  act(() => {
    store.dispatch(
      snapshot(id, "2", "waiting_user_input", [], [question("pending")]),
    );
  });
  expect(button("Mute microphone")).toBeEnabled();
  expect(canStart(store.getState(), id)).toBe(true);
  act(() => {
    store.dispatch(
      snapshot(
        id,
        "3",
        "waiting_user_input",
        [],
        [question("pending"), question("pending", "second")],
      ),
    );
  });
  expect(button("Microphone paused")).toBeDisabled();
  expect(canStart(store.getState(), id)).toBe(false);
  act(() => {
    store.dispatch(snapshot(id, "4", "waiting_user_input", [], []));
  });
  expect(button("Microphone paused")).toBeDisabled();
});

it("reads back a turn only after its own spoken answer to the question", () => {
  const { rt } = fixture();
  const task = {
    text: "Just the engine",
    sent: true,
    answering: offer,
    submission: { request: "req", client: "req" },
    resolve: vi.fn(),
  };
  const custom = (answer: string) => ({
    id: "area",
    disposition: "custom",
    answer,
  });
  const saved = (answers: object[], tool_call_id = "ask") => ({
    role: "user" as const,
    content: JSON.stringify({
      type: "ask_questions_answer",
      tool_call_id,
      answers,
    }),
    extra: { client_message_id: "req" },
  });
  const reply = {
    role: "assistant" as const,
    content: "Engine only",
    finish_reason: "stop" as const,
  };
  rt.thread.messages = [saved([custom("Just the engine")]), reply];
  expect(reviewedReply(rt, task)).toBe("Engine only");
  expect(reviewedReply(rt, { ...task, answering: undefined })).toBeUndefined();
  for (const answer of [
    saved([custom("All of it")]),
    saved([custom("Just the engine"), custom("All of it")]),
    saved([custom("Just the engine")], "other"),
    saved([{ id: "area", disposition: "answered", answer: "Just the engine" }]),
    saved([]),
    { ...saved([custom("Just the engine")]), content: "{not json" },
    { ...saved([]), content: "Just the engine" },
  ]) {
    rt.thread.messages = [answer, reply];
    expect(reviewedReply(rt, task)).toBeUndefined();
  }
});
