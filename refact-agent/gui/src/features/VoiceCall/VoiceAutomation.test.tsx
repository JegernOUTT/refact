import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { act as DomAct } from "react-dom/test-utils";
import {
  act as testingAct,
  cleanup,
  createDefaultChatState,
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
import { composerRenderer } from "../../components/ChatForm/composerBusFixture";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import {
  applyChatEvent,
  updateChatRuntimeFromSessionState,
} from "../Chat/Thread/actions";
import {
  runAutomation,
  type AutomationFeed,
  type AutomationProgress,
} from "../Feeds";
import { AutomationDock } from "../Feeds/AutomationDock";
import * as media from "./voiceTransport";
import { VoiceButton, VoiceDock, VoiceWorkspace } from "./VoiceDock";
import { microphoneBusy } from "./microphone";
import {
  agentModes,
  automationSummary,
  pausedWatches,
  progressCount,
  steering,
  watchesLabel,
} from "./voiceAutomationModel";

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

type Json = Record<string, unknown>;
type Feed = Json & { id: string; state: string; model: string };
type Snapshot = {
  desktop: { enabled: boolean; available: boolean };
  feeds: Feed[];
  progress?: Json & { controls: Json };
};

beforeEach(() => {
  server.use(
    goodUser,
    noCommandPreview,
    noCompletions,
    noTools,
    emptyWorktrees,
    trajectorySave,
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

const idle = (): Snapshot => ({
  desktop: { enabled: false, available: true },
  feeds: [],
});

function feed(id: string, state: string, extra: Json = {}): Feed {
  return {
    id,
    name: id,
    state,
    revision: 1,
    chat: "thread",
    model: "wake",
    matched: 0,
    emitted: 0,
    dropped: 0,
    last_seq: null,
    items: [],
    ...extra,
  };
}

// A small engine double: applies typed controls to its own state.
function engine(initial: Snapshot, getStatus = 200) {
  let state = initial;
  let refuse: { status: number; detail: string } | undefined;
  const gets: string[] = [];
  const posts: { op: string; args: Json }[] = [];
  const commands: Json[] = [];
  const apply = (op: string, args: Json) => {
    const id = args.id;
    const feeds = state.feeds.map((item) => {
      if (item.id !== id) return item;
      if (op === "pause") return { ...item, state: "paused" };
      if (op === "resume") return { ...item, state: "running" };
      if (op === "stop") return { ...item, state: "ended" };
      if (op === "update" && typeof args.model === "string")
        return { ...item, model: args.model };
      return item;
    });
    const desktop =
      op === "desktop_stop"
        ? { ...state.desktop, enabled: false }
        : state.desktop;
    const progress =
      op === "steer" && state.progress
        ? {
            ...state.progress,
            controls: {
              ...state.progress.controls,
              ...(args.controls as Json),
            },
          }
        : state.progress;
    state = { desktop, feeds, ...(progress ? { progress } : {}) };
  };
  server.use(
    http.get("*/v1/chats/:id/automation", ({ params }) => {
      gets.push(String(params.id));
      return getStatus === 200
        ? HttpResponse.json(state)
        : HttpResponse.json({ detail: "Not found" }, { status: getStatus });
    }),
    http.post("*/v1/chats/:id/automation", async ({ request }) => {
      const body = (await request.json()) as { op: string; args: Json };
      posts.push(body);
      if (refuse)
        return HttpResponse.json(
          { detail: refuse.detail },
          { status: refuse.status },
        );
      apply(body.op, body.args);
      return HttpResponse.json(state);
    }),
    http.post("*/v1/chats/:id/commands", async ({ request }) => {
      const body = (await request.json()) as Json;
      commands.push(body);
      return HttpResponse.json(
        { status: "queued", client_request_id: body.client_request_id },
        { status: 202 },
      );
    }),
  );
  return {
    gets,
    posts,
    commands,
    set: (next: Snapshot) => {
      state = next;
    },
    refuse: (status: number, detail: string) => {
      refuse = { status, detail };
    },
  };
}

async function call(
  initial: Snapshot,
  running = false,
  getStatus = 200,
  dock = false,
) {
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  const rt = chat.threads[id];
  rt.thread.model = "openai/gpt-4o";
  rt.settings_revision = revision;
  rt.session_state = running ? "executing_tools" : "idle";
  rt.waiting_for_response = running;
  const backend = engine(initial, getStatus);
  const transport = {
    close: vi.fn(),
    setMicMuted: vi.fn(),
    setSpeakerMuted: vi.fn(),
    interrupt: vi.fn(),
  };
  const start = vi
    .spyOn(media, "startVoiceTransport")
    .mockReturnValue(transport);
  const view = render(
    provideSessionPermissions(
      { mode: "off", caller: { kind: "owner", account: null } },
      <VoiceWorkspace>
        <VoiceButton chatId={id} onOpenChange={() => undefined} />
        <VoiceDock chatId={id} editing={false} />
        {dock && <AutomationDock chatId={id} />}
      </VoiceWorkspace>,
    ),
    { preloadedState: { chat, config } },
  );
  await view.user.click(button("Voice"));
  await view.user.click(button("Start voice"));
  expect(start).toHaveBeenCalledOnce();
  const events = start.mock.calls[0][1];
  act(() => events.connected());
  await waitFor(() => expect(backend.gets).toEqual([id]));
  return { ...view, ...backend, id, events, transport };
}

const progress = (controls: Json): NonNullable<Snapshot["progress"]> => ({
  run_id: "run-7",
  label: "Review builds",
  done: 7,
  total: 42,
  controls,
});

it("steers only changed task values on the same run and stops the task without ending voice", async () => {
  const { user, posts, commands, transport, store, id, gets } = await call(
    {
      ...idle(),
      progress: progress({
        branch: "all",
        limit: 5,
        retry: true,
        filters: { state: "Failed" },
      }),
    },
    true,
  );
  const strip = await screen.findByTestId("voice-automation");
  expect(within(strip).getByText("Review builds")).toBeVisible();
  expect(within(strip).getByText("7/42")).toBeVisible();
  await user.click(screen.getByTestId("voice-automation-progress"));
  const panel = await screen.findByTestId("voice-automation-steer");
  expect(within(panel).getByText("7 of 42")).toBeVisible();
  expect(within(panel).getByRole("progressbar")).toHaveAttribute(
    "aria-valuenow",
    "17",
  );
  expect(within(panel).getByText('{"state":"Failed"}')).toBeVisible();
  expect(within(panel).getByLabelText("Retry")).toBeChecked();
  const apply = within(panel).getByRole("button", { name: "Apply" });
  expect(apply).toBeDisabled();
  const branch = within(panel).getByLabelText("Branch");
  await user.clear(branch);
  await user.type(branch, "main");
  const limit = within(panel).getByLabelText("Limit");
  await user.clear(limit);
  expect(apply).toBeDisabled();
  await user.type(limit, "5");
  expect(apply).toBeEnabled();
  await user.click(apply);
  await waitFor(() =>
    expect(posts).toEqual([
      { op: "steer", args: { run_id: "run-7", controls: { branch: "main" } } },
    ]),
  );
  expect(await within(panel).findByText("Sent to the task.")).toBeVisible();
  expect(within(panel).getByLabelText("Branch")).toHaveValue("main");
  expect(apply).toBeDisabled();

  await user.keyboard("{Escape}");
  await user.click(button("Stop task"));
  await waitFor(() =>
    expect(commands).toEqual([
      expect.objectContaining({ type: "abort" }) as unknown,
    ]),
  );
  expect(transport.close).not.toHaveBeenCalled();
  expect(button("End voice")).toBeEnabled();

  await user.click(button("End voice"));
  expect(transport.close).toHaveBeenCalledOnce();
  expect(screen.queryByTestId("voice-automation")).toBeNull();
  act(() => {
    store.dispatch(
      applyChatEvent({ type: "feed_updated", chat_id: id, seq: "9", id: "" }),
    );
  });
  expect(gets).toHaveLength(1);
  expect(posts).toHaveLength(1);
  expect(commands).toHaveLength(1);
});

it("pauses, resumes, retargets and stops watches and ends computer use only through typed controls", async () => {
  const { user, posts, commands, events, transport } = await call({
    desktop: { enabled: true, available: true },
    feeds: [
      feed("checkout", "running", {
        name: "Checkout errors",
        emitted: 3,
        dropped: 1,
      }),
      feed("console", "paused", { name: "Console", model: "next", emitted: 1 }),
      feed("old", "ended", { name: "Old watch" }),
    ],
  });
  const strip = await screen.findByTestId("voice-automation");
  expect(within(strip).getByText("2 watches")).toBeVisible();
  expect(within(strip).getByText("1 paused")).toBeVisible();
  expect(within(strip).getByText("Computer use")).toBeVisible();
  expect(screen.queryByRole("button", { name: "Stop task" })).toBeNull();

  act(() => {
    events.transcript("user", "stop the checkout watch", false);
    events.transcript("user", "stop the checkout watch", true);
  });
  const abort = new AbortController();
  const answer = vi.fn();
  act(() => {
    void events.task("Stop the checkout watch", abort.signal).then(answer);
  });
  const request = screen.getByTestId("voice-request");
  expect(
    within(request).getByTestId("voice-request-context"),
  ).toHaveTextContent("Active now: 2 watches (1 paused) · computer use on.");
  expect(
    within(request).getByRole("button", { name: "Send to chat" }),
  ).toBeEnabled();
  expect(posts).toEqual([]);

  await user.click(screen.getByTestId("voice-automation-feeds"));
  const rows = await screen.findAllByTestId("voice-automation-feed");
  expect(rows.map((row) => row.getAttribute("data-feed-id"))).toEqual([
    "checkout",
    "console",
  ]);
  const row = (feedId: string) => {
    const item = screen
      .getAllByTestId("voice-automation-feed")
      .find((element) => element.getAttribute("data-feed-id") === feedId);
    if (!item) throw new Error(`No watch row for ${feedId}`);
    return within(item);
  };
  expect(row("checkout").getByText("3 events · 1 dropped")).toBeVisible();
  expect(row("checkout").getByRole("radiogroup").textContent).toBe("");
  for (const name of ["Pause", "Stop"]) {
    const button = row("checkout").getByRole("button", { name });
    expect(button.textContent).toBe("");
    expect(button.querySelector("svg")).toBeInTheDocument();
  }
  await user.click(row("checkout").getByRole("button", { name: "Pause" }));
  await waitFor(() =>
    expect(
      row("checkout").getByRole("button", { name: "Resume" }),
    ).toBeEnabled(),
  );
  await user.click(row("console").getByRole("button", { name: "Resume" }));
  await waitFor(() =>
    expect(row("console").getByRole("button", { name: "Pause" })).toBeEnabled(),
  );
  await user.click(row("checkout").getByRole("radio", { name: "Off" }));
  await waitFor(() =>
    expect(row("checkout").getByRole("radio", { name: "Off" })).toBeChecked(),
  );
  await user.click(row("checkout").getByRole("button", { name: "Stop" }));
  await waitFor(() =>
    expect(
      screen
        .getAllByTestId("voice-automation-feed")
        .map((item) => item.getAttribute("data-feed-id")),
    ).toEqual(["console"]),
  );
  await user.keyboard("{Escape}");
  await user.click(button("End computer use"));
  await waitFor(() =>
    expect(screen.queryByTestId("voice-automation-desktop")).toBeNull(),
  );
  expect(posts).toEqual([
    { op: "pause", args: { id: "checkout" } },
    { op: "resume", args: { id: "console" } },
    { op: "update", args: { id: "checkout", model: "off" } },
    { op: "stop", args: { id: "checkout" } },
    { op: "desktop_stop", args: {} },
  ]);

  await user.click(
    within(request).getByRole("button", { name: "Handled in Refact" }),
  );
  expect(answer).toHaveBeenCalledExactlyOnceWith("private");
  expect(commands).toEqual([]);
  expect(posts).toHaveLength(5);
  expect(transport.close).not.toHaveBeenCalled();
});

it("keeps plain requests plain until automation appears and labels requests queued behind running work", async () => {
  const { user, store, id, set, gets, commands, events } = await call(idle());
  const abort = new AbortController();
  act(() => {
    void events.task("Retry the failed builds", abort.signal);
  });
  const request = screen.getByTestId("voice-request");
  expect(screen.queryByTestId("voice-automation")).toBeNull();
  expect(within(request).queryByTestId("voice-request-context")).toBeNull();
  expect(
    within(request).queryByRole("button", { name: "Handled in Refact" }),
  ).toBeNull();
  expect(
    within(request).getByRole("button", { name: "Send to chat" }),
  ).toBeEnabled();
  expect(
    within(request).getByRole("button", { name: "Speak status" }),
  ).toBeEnabled();

  set({ ...idle(), progress: progress({}) });
  act(() => {
    store.dispatch(
      applyChatEvent({
        type: "feed_updated",
        chat_id: "another-chat",
        seq: "3",
        id: "",
      }),
    );
  });
  expect(gets).toHaveLength(1);
  act(() => {
    store.dispatch(
      applyChatEvent({ type: "feed_updated", chat_id: id, seq: "4", id: "" }),
    );
    store.dispatch(
      updateChatRuntimeFromSessionState({
        id,
        session_state: "executing_tools",
      }),
    );
  });
  expect(await screen.findByTestId("voice-automation")).toBeVisible();
  expect(gets).toHaveLength(2);
  const context = within(request).getByTestId("voice-request-context");
  expect(context).toHaveTextContent("Active now: Review builds 7/42.");
  expect(context).toHaveTextContent(
    "A queued request runs after the current response and tools.",
  );
  await user.click(screen.getByTestId("voice-automation-progress"));
  expect(
    await screen.findByText("This task has no options to change."),
  ).toBeVisible();
  await user.keyboard("{Escape}");
  await user.click(
    within(request).getByRole("button", { name: "Queue in chat" }),
  );
  await waitFor(() => expect(commands).toHaveLength(1));
  expect(commands[0]).toEqual({
    type: "user_message",
    content: "Retry the failed builds",
    priority: false,
    client_request_id: expect.any(String) as unknown,
    client_message_id: expect.any(String) as unknown,
  });
});

it("hides automation and status the engine refuses without an error or touching the call", async () => {
  const { transport, events } = await call(idle(), true, 404);
  expect(screen.queryByTestId("voice-automation")).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
  const abort = new AbortController();
  act(() => {
    void events.task("Is the deploy still running?", abort.signal);
  });
  const request = screen.getByTestId("voice-request");
  expect(
    within(request).queryByRole("button", { name: "Speak status" }),
  ).toBeNull();
  expect(
    within(request).getByRole("button", { name: "Queue in chat" }),
  ).toBeEnabled();
  expect(button("End voice")).toBeEnabled();
  expect(transport.close).not.toHaveBeenCalled();
});

it("answers a status request only with the engine-computed status code", async () => {
  const { user, events, posts, commands, transport } = await call(
    {
      desktop: { enabled: true, available: true },
      feeds: [feed("checkout", "running", { name: "Checkout secret" })],
      progress: progress({ branch: "private-branch" }),
    },
    true,
  );
  await screen.findByTestId("voice-automation");
  act(() => {
    events.transcript("user", "how far along is the deploy", true);
  });
  const abort = new AbortController();
  const answer = vi.fn();
  act(() => {
    void events.task("How far along is it?", abort.signal).then(answer);
  });
  const request = screen.getByTestId("voice-request");
  await user.click(
    within(request).getByRole("button", { name: "Speak status" }),
  );
  expect(answer).toHaveBeenCalledExactlyOnceWith("automation_status");
  expect(screen.queryByTestId("voice-request")).toBeNull();
  expect(screen.getByTestId("voice-automation")).toBeVisible();
  expect(posts).toEqual([]);
  expect(commands).toEqual([]);
  expect(transport.close).not.toHaveBeenCalled();
});

it("keeps a refused control's reason and the user's edit until dismissed", async () => {
  const { user, refuse, gets, posts, transport } = await call(
    { ...idle(), progress: progress({ branch: "all" }) },
    true,
  );
  refuse(409, "The task moved past that checkpoint.");
  await user.click(await screen.findByTestId("voice-automation-progress"));
  const panel = await screen.findByTestId("voice-automation-steer");
  const branch = within(panel).getByLabelText("Branch");
  await user.clear(branch);
  await user.type(branch, "main{Enter}");
  const alert = await screen.findByTestId("voice-automation-error");
  expect(alert).toHaveTextContent("The task moved past that checkpoint.");
  expect(posts).toEqual([
    { op: "steer", args: { run_id: "run-7", controls: { branch: "main" } } },
  ]);
  await waitFor(() => expect(gets.length).toBeGreaterThan(1));
  expect(screen.getByTestId("voice-automation-error")).toBeVisible();
  expect(within(panel).getByLabelText("Branch")).toHaveValue("main");
  await user.keyboard("{Escape}");
  await user.click(button("Dismiss automation error"));
  expect(screen.queryByTestId("voice-automation-error")).toBeNull();
  expect(transport.close).not.toHaveBeenCalled();
});

it("never carries an unapplied edit over to a different run", async () => {
  const { user, set, store, id, posts } = await call(
    { ...idle(), progress: progress({ branch: "all" }) },
    true,
  );
  await user.click(await screen.findByTestId("voice-automation-progress"));
  const branch = () =>
    within(screen.getByTestId("voice-automation-steer")).getByLabelText(
      "Branch",
    );
  await user.clear(branch());
  await user.type(branch(), "main");
  set({
    ...idle(),
    progress: { ...progress({ branch: "all" }), run_id: "run-8", done: 0 },
  });
  act(() => {
    store.dispatch(
      applyChatEvent({ type: "feed_updated", chat_id: id, seq: "5", id: "" }),
    );
  });
  await waitFor(() => expect(branch()).toHaveValue("all"));
  const apply = screen.getByRole("button", { name: "Apply" });
  expect(apply).toBeDisabled();
  await user.clear(branch());
  await user.type(branch(), "dev");
  await user.click(apply);
  await waitFor(() =>
    expect(posts).toEqual([
      { op: "steer", args: { run_id: "run-8", controls: { branch: "dev" } } },
    ]),
  );
});

it("offers only the controls each watch state supports", async () => {
  const { user } = await call({
    ...idle(),
    feeds: [
      feed("arming", "arming", { name: "Arming watch" }),
      feed("ending", "ending", { name: "Ending watch", model: "off" }),
    ],
  });
  await user.click(await screen.findByTestId("voice-automation-feeds"));
  const rows = await screen.findAllByTestId("voice-automation-feed");
  const [arming, ending] = rows.map((row) => within(row));
  expect(arming.getByRole("button", { name: "Stop" })).toBeEnabled();
  expect(arming.queryByRole("button", { name: "Pause" })).toBeNull();
  expect(arming.queryByRole("button", { name: "Resume" })).toBeNull();
  expect(arming.getByRole("radio", { name: "Wake" })).toBeChecked();
  expect(ending.getByText("Ending")).toBeVisible();
  expect(ending.queryAllByRole("button")).toEqual([]);
  expect(ending.queryAllByRole("radio")).toEqual([]);
});

it("shows a refused control while voice owns this chat with nothing running", async () => {
  const { store, id, refuse } = await call(idle());
  expect(screen.queryByTestId("voice-automation")).toBeNull();
  refuse(409, "No display server");
  await act(async () => {
    await runAutomation(store, id, "desktop_start");
  });
  expect(await screen.findByTestId("voice-automation-error")).toHaveTextContent(
    "No display server",
  );
});

it("hands automation controls back to the dock when voice disconnects", async () => {
  const { events } = await call(
    { ...idle(), desktop: { enabled: true, available: true } },
    false,
    200,
    true,
  );
  expect(await screen.findByTestId("voice-automation-desktop")).toBeVisible();
  expect(screen.queryByTestId("automation-dock")).toBeNull();
  act(() => events.disconnected("Connection lost"));
  expect(await screen.findByTestId("desktop-status")).toHaveTextContent(
    "Computer use on",
  );
  expect(screen.queryByTestId("voice-automation")).toBeNull();
  expect(
    screen.getAllByRole("button", { name: "End computer use" }),
  ).toHaveLength(1);
});

it("counts every watch row it lists while Active now keeps to the spoken ones, and never offers Wake without chat", async () => {
  const { user, events } = await call({
    ...idle(),
    feeds: [
      feed("shown", "running", { name: "Shown watch" }),
      feed("hidden", "running", {
        name: "Hidden watch",
        chat: "off",
        model: "next",
      }),
      feed("closing", "ending", { name: "Closing watch", model: "off" }),
      feed("quiet", "paused", {
        name: "Quiet watch",
        chat: "off",
        model: "off",
      }),
    ],
  });
  // The chip counts the rows its menu lists, chat-off and ending ones too.
  const chip = await screen.findByTestId("voice-automation-feeds");
  expect(chip).toHaveAccessibleName("4 watches, 1 paused, watch options");
  expect(within(chip).getByText("4 watches")).toBeVisible();
  expect(within(chip).getByText("1 paused")).toBeVisible();

  // What voice hears stays in step with the engine: shown in chat and live.
  const abort = new AbortController();
  act(() => {
    void events.task("What is running?", abort.signal);
  });
  const request = screen.getByTestId("voice-request");
  expect(
    within(request).getByTestId("voice-request-context"),
  ).toHaveTextContent("Active now: 1 watch.");

  await user.click(chip);
  const list = await screen.findByTestId("voice-automation-feed-list");
  expect(within(list).getByText("4 watches")).toBeVisible();
  const rows = within(list).getAllByTestId("voice-automation-feed");
  expect(rows.map((row) => row.getAttribute("data-feed-id"))).toEqual([
    "shown",
    "hidden",
    "closing",
    "quiet",
  ]);
  const [shown, hidden, closing, quiet] = rows.map((row) => within(row));
  expect(shown.getByRole("radio", { name: "Wake" })).toBeChecked();
  expect(hidden.getByRole("radio", { name: "Next" })).toBeChecked();
  expect(hidden.queryByRole("radio", { name: "Wake" })).toBeNull();
  expect(hidden.getByText(/not shown in chat/)).toBeVisible();
  expect(hidden.getByRole("button", { name: "Pause" })).toBeEnabled();
  expect(closing.getByText("Ending")).toBeVisible();
  expect(quiet.getByText("Paused")).toBeVisible();
  expect(quiet.getByRole("button", { name: "Resume" })).toBeEnabled();
  expect(quiet.getByRole("radio", { name: "Off" })).toBeChecked();
  expect(quiet.queryByRole("radio", { name: "Wake" })).toBeNull();
});

describe("voice automation model", () => {
  it("counts watches exactly as the engine speaks them", () => {
    const watch = (
      id: string,
      state: string,
      chat: string,
    ): AutomationFeed => ({
      id,
      name: id,
      state,
      revision: 1,
      chat,
      model: "next",
      matched: 0,
      emitted: 0,
      dropped: 0,
      last_seq: null,
      items: [],
    });
    // The engine's automation_status fixture speaks 2 running, 1 paused.
    const feeds = [
      watch("a", "running", "thread"),
      watch("b", "arming", "latest"),
      watch("c", "paused", "each"),
      watch("d", "running", "off"),
      watch("e", "ending", "thread"),
      watch("f", "ended", "thread"),
    ];
    expect(
      automationSummary({ progress: undefined, feeds, desktop: false }),
    ).toBe("3 watches (1 paused)");
    expect(
      automationSummary({
        progress: undefined,
        feeds: feeds.slice(3),
        desktop: false,
      }),
    ).toBeUndefined();
    // The chip counts the rows it lists as given; only the summary narrows.
    const rows = [watch("g", "paused", "off"), watch("h", "paused", "thread")];
    expect(watchesLabel(rows)).toBe("2 watches");
    expect(pausedWatches(rows)).toBe(2);
    expect(
      automationSummary({ progress: undefined, feeds: rows, desktop: false }),
    ).toBe("1 watch (1 paused)");
    expect(agentModes({ chat: "off" }).map((mode) => mode.value)).toEqual([
      "next",
      "off",
    ]);
    expect(agentModes({ chat: "thread" }).map((mode) => mode.value)).toEqual([
      "wake",
      "next",
      "off",
    ]);
  });

  it("changes only declared values and keeps their JSON types", () => {
    const controls = { branch: "all", limit: 5, retry: true, filters: {} };
    expect(
      steering(controls, {
        branch: "main",
        limit: " 7 ",
        retry: true,
        unknown: "x",
      }),
    ).toEqual({ changes: { branch: "main", limit: 7 }, invalid: false });
    expect(steering(controls, { limit: "seven" })).toEqual({
      changes: {},
      invalid: true,
    });
    expect(steering(controls, { limit: "" }).invalid).toBe(true);
    expect(steering(controls, { retry: "yes" }).invalid).toBe(true);
  });

  it("summarizes running work without inventing totals", () => {
    const task: AutomationProgress = {
      label: " ",
      done: 3,
      total: null,
      controls: {},
    };
    expect(progressCount(task)).toBe("3 done");
    expect(
      automationSummary({ progress: task, feeds: [], desktop: true }),
    ).toBe("Task 3 done · computer use on");
    expect(
      automationSummary({ progress: undefined, feeds: [], desktop: false }),
    ).toBeUndefined();
  });
});
