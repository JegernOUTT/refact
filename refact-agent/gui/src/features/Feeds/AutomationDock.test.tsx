import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { act as DomAct } from "react-dom/test-utils";
import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { eventBusSlice } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import {
  act as testingAct,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { newOrdinaryChat } from "../Chat/Thread/actions";
import { selectCurrentThreadId } from "../Chat/Thread/selectors";
import { setApiKey } from "../Config/configSlice";
import { VoiceContext } from "../VoiceCall/voiceContext";
import { AutomationDock } from "./AutomationDock";
import { resetAutomationStore } from "./automationStore";
import { ComputerUseButton } from "./ComputerUseButton";
import { useComputerUse } from "./useComputerUse";

const act = testingAct as typeof DomAct;

const CHAT = "11111111-2222-4333-8444-555555555555";
const REAL = "99999999-8888-4777-8666-555555555555";
const config = {
  host: "ide" as const,
  lspPort: 8001,
  lspUrl: "http://127.0.0.1:8001",
  themeProps: {},
  apiKey: "key",
};
const owner = {
  mode: "off",
  caller: { kind: "owner", account: null },
} as const;
const member = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "u1", username: "m", role: "user" },
  },
} as const;

type Json = Record<string, unknown>;
let state: Json;
let posts: { chat: string; body: Json }[];
let refuse: string | null;
let status: Json;
let statusRequests: { path: string; query: string; auth: string | null }[];
let mounted: AppStore | null = null;

function deferred() {
  let resolve: () => void = () => undefined;
  const promise = new Promise<void>((done) => (resolve = done));
  return { promise, resolve };
}

/** Engine-wide desktop availability, the only thing a draft may ask. */
function draftAvailability(
  respond: (index: number) => Response | Promise<Response>,
) {
  server.use(
    http.get("*/v1/automation/status", ({ request }) => {
      const url = new URL(request.url);
      statusRequests.push({
        path: url.pathname,
        query: url.search,
        auth: request.headers.get("Authorization"),
      });
      return respond(statusRequests.length - 1);
    }),
  );
}

function createChats() {
  const created: Json[] = [];
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Json;
      created.push(body);
      return HttpResponse.json({
        status: "created",
        chat_id: REAL,
        settings_revision: "0123456789abcdef0123456789abcdef.0000000000000001",
        client_request_id: body.client_request_id,
      });
    }),
  );
  return created;
}

/** Like ChatForm: the toggle shows the composer's one `useComputerUse`. */
function Harness({ chatId }: { chatId?: string }) {
  const current = useAppSelector(selectCurrentThreadId);
  const id = chatId ?? current;
  const computer = useComputerUse(id);
  return (
    <>
      <AutomationDock chatId={id} />
      <ComputerUseButton computer={computer} />
    </>
  );
}

function mount(
  ui: React.ReactElement,
  session: typeof owner | typeof member = owner,
) {
  const result = render(provideSessionPermissions(session, ui), {
    preloadedState: { config },
  });
  mounted = result.store;
  return result;
}

beforeEach(() => {
  state = { desktop: { enabled: false, available: true }, feeds: [] };
  posts = [];
  refuse = null;
  status = { desktop: { enabled: false, available: true }, feeds: [] };
  statusRequests = [];
  draftAvailability(() => HttpResponse.json(status));
  server.use(
    http.get("*/v1/chats/:id/automation", () => HttpResponse.json(state)),
    http.post("*/v1/chats/:id/automation", async ({ request, params }) => {
      const body = (await request.json()) as Json;
      posts.push({ chat: String(params.id), body });
      if (refuse) return HttpResponse.json({ detail: refuse }, { status: 409 });
      const desktop = state.desktop as Json;
      if (body.op === "desktop_start")
        state = { ...state, desktop: { ...desktop, enabled: true } };
      if (body.op === "desktop_stop")
        state = { ...state, desktop: { ...desktop, enabled: false } };
      if (body.op === "steer") {
        const progress = state.progress as Json;
        state = {
          ...state,
          progress: {
            ...progress,
            controls: {
              ...(progress.controls as Json),
              ...((body.args as Json).controls as Json),
            },
          },
        };
      }
      return HttpResponse.json(state);
    }),
  );
});

afterEach(() => {
  if (mounted) resetAutomationStore(mounted);
  mounted = null;
});

describe("Computer use control", () => {
  it("starts and ends this chat's desktop session from the composer and the dock", async () => {
    const { user } = mount(<Harness chatId={CHAT} />);
    const start = await screen.findByRole("button", { name: "Start desktop" });
    expect(start).toHaveAttribute("data-testid", "computer-use-toggle");
    expect(start).toHaveAttribute("data-desktop-enabled", "false");
    expect(screen.queryByTestId("automation-dock")).not.toBeInTheDocument();
    await user.click(start);
    const stop = await screen.findByRole("button", { name: "Stop desktop" });
    expect(stop).toHaveAttribute("aria-pressed", "true");
    expect(stop).toHaveAttribute("data-desktop-enabled", "true");
    expect(screen.getByTestId("desktop-status")).toHaveTextContent(
      "Computer use on",
    );
    await user.click(screen.getByRole("button", { name: "End computer use" }));
    await screen.findByRole("button", { name: "Start desktop" });
    expect(posts).toEqual([
      { chat: CHAT, body: { op: "desktop_start", args: {} } },
      { chat: CHAT, body: { op: "desktop_stop", args: {} } },
    ]);
    // A real chat reads its own automation; the engine-wide status is for drafts.
    expect(statusRequests).toEqual([]);
  });

  it("explains why the desktop is unavailable instead of trying to start it", async () => {
    state = {
      desktop: {
        enabled: false,
        available: false,
        reason: "No display server",
      },
      feeds: [],
    };
    const { user } = mount(<Harness chatId={CHAT} />);
    const start = await screen.findByRole("button", { name: "Start desktop" });
    expect(start).toHaveAttribute("aria-disabled", "true");
    expect(screen.getByTestId("desktop-unavailable")).toHaveTextContent(
      "No display server",
    );
    expect(start).toHaveAccessibleDescription("No display server");
    await user.click(start);
    expect(posts).toEqual([]);
  });

  it("is offered only to sessions that may run the host runtime", async () => {
    mount(<Harness chatId={CHAT} />, member);
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Start desktop" }),
      ).toBeNull(),
    );
    expect(screen.queryByTestId("computer-use-toggle")).not.toBeInTheDocument();
  });

  it("starts before the first message by creating the real chat first", async () => {
    const created: Json[] = [];
    server.use(
      http.post("*/v1/chats", async ({ request }) => {
        const body = (await request.json()) as Json;
        created.push(body);
        return HttpResponse.json({
          status: "created",
          chat_id: REAL,
          settings_revision:
            "0123456789abcdef0123456789abcdef.0000000000000001",
          client_request_id: body.client_request_id,
        });
      }),
    );
    const view = mount(<Harness />);
    view.store.dispatch(newOrdinaryChat());
    const draftId = selectCurrentThreadId(view.store.getState());
    expect(draftId.startsWith("draft:")).toBe(true);
    await view.user.click(
      await screen.findByRole("button", { name: "Start desktop" }),
    );
    await screen.findByRole("button", { name: "Stop desktop" });
    expect(created).toHaveLength(1);
    expect(selectCurrentThreadId(view.store.getState())).toBe(REAL);
    expect(posts).toEqual([
      { chat: REAL, body: { op: "desktop_start", args: {} } },
    ]);
    expect(statusRequests.length).toBeGreaterThan(0);
    for (const request of statusRequests)
      expect(request).toEqual({
        path: "/v1/automation/status",
        query: "",
        auth: "Bearer key",
      });
  });

  it("explains an unavailable desktop on a draft without creating its chat", async () => {
    status = {
      desktop: {
        enabled: false,
        available: false,
        reason: "No display server",
      },
      feeds: [],
    };
    const created = createChats();
    const view = mount(<Harness />);
    view.store.dispatch(newOrdinaryChat());
    const draftId = selectCurrentThreadId(view.store.getState());
    const start = await screen.findByRole("button", { name: "Start desktop" });
    expect(start).toHaveAttribute("aria-disabled", "true");
    expect(start).toHaveAccessibleDescription("No display server");
    await view.user.click(start);
    await new Promise((done) => setTimeout(done, 30));
    expect(created).toEqual([]);
    expect(posts).toEqual([]);
    expect(selectCurrentThreadId(view.store.getState())).toBe(draftId);
    expect(statusRequests.length).toBeGreaterThan(0);
    for (const request of statusRequests)
      expect(request).toMatchObject({
        path: "/v1/automation/status",
        query: "",
      });
  });

  it("asks a draft's availability again for a new identity and drops the old answer", async () => {
    const old = deferred();
    const next = deferred();
    draftAvailability((index) =>
      index === 0
        ? old.promise.then(() =>
            HttpResponse.json({
              desktop: {
                enabled: false,
                available: false,
                reason: "Old identity",
              },
              feeds: [],
            }),
          )
        : next.promise.then(() => HttpResponse.json(status)),
    );
    const view = mount(<Harness />);
    view.store.dispatch(newOrdinaryChat());
    await waitFor(() => expect(statusRequests).toHaveLength(1));
    view.store.dispatch(setApiKey("two"));
    await waitFor(() => expect(statusRequests).toHaveLength(2));
    next.resolve();
    const start = await screen.findByRole("button", { name: "Start desktop" });
    old.resolve();
    await new Promise((done) => setTimeout(done, 30));
    expect(start).not.toHaveAttribute("aria-disabled");
    expect(screen.queryByTestId("desktop-unavailable")).not.toBeInTheDocument();
    expect(statusRequests.map((request) => request.auth)).toEqual([
      "Bearer key",
      "Bearer two",
    ]);
  });

  it("asks a draft's availability again after a failed ask only when the event bus reconnects", async () => {
    draftAvailability((index) =>
      index === 0
        ? HttpResponse.json({ detail: "Engine restarting" }, { status: 503 })
        : HttpResponse.json(status),
    );
    const created = createChats();
    const view = mount(<Harness />);
    view.store.dispatch(newOrdinaryChat());
    const draftId = selectCurrentThreadId(view.store.getState());
    await waitFor(() => expect(statusRequests).toHaveLength(1));
    // A failed ask offers no control and is not retried on its own.
    await new Promise((done) => setTimeout(done, 30));
    expect(statusRequests).toHaveLength(1);
    expect(screen.queryByTestId("computer-use-toggle")).not.toBeInTheDocument();
    const bus = (next: "reconnecting" | "connected") =>
      act(() => {
        view.store.dispatch(
          eventBusSlice.actions.statusChanged({ status: next }),
        );
      });
    bus("reconnecting");
    await new Promise((done) => setTimeout(done, 30));
    expect(statusRequests).toHaveLength(1);

    // The same mounted composer recovers on the reconnect.
    bus("connected");
    const start = await screen.findByRole("button", { name: "Start desktop" });
    expect(start).not.toHaveAttribute("aria-disabled");
    expect(statusRequests).toHaveLength(2);

    // A confirmed answer stands through later reconnects.
    bus("reconnecting");
    bus("connected");
    await new Promise((done) => setTimeout(done, 30));
    expect(statusRequests).toHaveLength(2);
    expect(screen.getByRole("button", { name: "Start desktop" })).toBeEnabled();
    expect(created).toEqual([]);
    expect(posts).toEqual([]);
    expect(selectCurrentThreadId(view.store.getState())).toBe(draftId);
  });

  it("never asks a draft's availability for a session that may not run the host runtime", async () => {
    const view = mount(<Harness />, member);
    view.store.dispatch(newOrdinaryChat());
    await new Promise((done) => setTimeout(done, 30));
    expect(statusRequests).toEqual([]);
    expect(screen.queryByTestId("computer-use-toggle")).not.toBeInTheDocument();
  });

  it("shows a refused first start on the chat it created", async () => {
    const created = createChats();
    refuse = "No display server";
    const view = mount(<Harness />);
    view.store.dispatch(newOrdinaryChat());
    await view.user.click(
      await screen.findByRole("button", { name: "Start desktop" }),
    );
    expect(await screen.findByTestId("automation-error")).toHaveTextContent(
      "No display server",
    );
    expect(created).toHaveLength(1);
    expect(selectCurrentThreadId(view.store.getState())).toBe(REAL);
    expect(posts).toEqual([
      { chat: REAL, body: { op: "desktop_start", args: {} } },
    ]);
  });
});

describe("Automation dock", () => {
  beforeEach(() => {
    state = {
      desktop: { enabled: false, available: true },
      feeds: [],
      progress: {
        run_id: "run-7",
        label: "Review builds",
        done: 3,
        total: 10,
        controls: { branch: "all", limit: 5, dry: false },
      },
    };
  });

  it("shows workflow progress and steers named controls with their JSON types", async () => {
    const { user } = mount(<Harness chatId={CHAT} />);
    const bar = await screen.findByRole("progressbar", {
      name: "Review builds",
    });
    expect(bar).toHaveAttribute("data-testid", "automation-progress");
    expect(bar).toHaveAttribute("aria-valuenow", "3");
    expect(bar).toHaveAttribute("aria-valuemax", "10");
    const apply = screen.getByRole("button", { name: "Apply changes" });
    expect(apply).toBeDisabled();
    await user.clear(screen.getByLabelText("branch"));
    await user.type(screen.getByLabelText("branch"), "main");
    await user.clear(screen.getByLabelText("limit"));
    await user.type(screen.getByLabelText("limit"), "7");
    await user.click(screen.getByLabelText("dry"));
    await user.click(apply);
    await waitFor(() =>
      expect(screen.getByLabelText("branch")).toHaveValue("main"),
    );
    expect(posts).toEqual([
      {
        chat: CHAT,
        body: {
          op: "steer",
          args: {
            run_id: "run-7",
            controls: { branch: "main", limit: 7, dry: true },
          },
        },
      },
    ]);
    expect(
      screen.getByRole("button", { name: "Apply changes" }),
    ).toBeDisabled();
  });

  it("refuses a control value of the wrong type without contacting the engine", async () => {
    const { user } = mount(<Harness chatId={CHAT} />);
    const limit = await screen.findByLabelText("limit");
    await user.clear(limit);
    await user.type(limit, "lots");
    await user.click(screen.getByRole("button", { name: "Apply changes" }));
    expect(await screen.findByText("limit must be a number.")).toBeVisible();
    expect(posts).toEqual([]);
  });

  it("keeps a refused control visible until dismissed", async () => {
    refuse = "The selected workflow has ended";
    const { user } = mount(<Harness chatId={CHAT} />);
    const branch = await screen.findByLabelText("branch");
    await user.type(branch, "-x");
    await user.click(screen.getByRole("button", { name: "Apply changes" }));
    const alert = await screen.findByTestId("automation-error");
    expect(alert).toHaveTextContent("The selected workflow has ended");
    // The follow-up refresh must not erase the reason.
    await new Promise((done) => setTimeout(done, 30));
    expect(screen.getByTestId("automation-error")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Dismiss error" }));
    expect(screen.queryByTestId("automation-error")).not.toBeInTheDocument();
  });

  it("steps aside while a live voice call in this chat owns the controls", async () => {
    const voice = {
      subscribe: () => () => undefined,
      owner: () => CHAT,
      snapshot: () => ({ phase: "listening" }),
    };
    mount(
      <VoiceContext.Provider value={voice as never}>
        <Harness chatId={CHAT} />
      </VoiceContext.Provider>,
    );
    await screen.findByRole("button", { name: "Start desktop" });
    expect(screen.queryByTestId("automation-dock")).not.toBeInTheDocument();
  });
});
