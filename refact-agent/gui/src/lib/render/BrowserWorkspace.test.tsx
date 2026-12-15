import { Profiler, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import type { act as DomAct } from "react-dom/test-utils";
import { Provider } from "react-redux";
import {
  act as rtlAct,
  fireEvent,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { store } from "../../app/store";
import { useVerifiedSession } from "../../features/Auth/AuthGate/authPermissions";
import { setCurrentProjectInfo } from "../../features/Chat/currentProject";
import { createChatWithId } from "../../features/Chat/Thread";
import { selectOpenThreadIds } from "../../features/Chat/Thread/selectors";
import { updateConfig, type Config } from "../../features/Config/configSlice";
import { useAccountNavigation } from "../../features/Users/AccountNavigation";
import {
  createWorkspace,
  selectNamedWorkspaces,
} from "../../features/Workspace/namedWorkspaces";
import { useSharedWorkspaces } from "../../features/Workspace/useSharedWorkspaces";
import {
  accountChanged,
  getEventBusAccount,
} from "../../services/refact/eventBus/account";
import {
  eventBusSlice,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import {
  getProjectStorageNamespace,
  loadPersistedActiveTab,
  loadPersistedChatTabs,
  savePersistedActiveTab,
  sharedWorkspaceCacheState,
} from "../../utils/chatUiPersistence";
import { BrowserWorkspace } from "./BrowserWorkspace";
import { renderApp } from "./RenderApp";

const act = rtlAct as typeof DomAct;
const app = vi.fn();
vi.mock("../../features/Workspace/WorkspaceSurfaceRoutes", () => ({
  WorkspaceSurfaceRoutes: function Probe() {
    useSharedWorkspaces(true);
    const session = useVerifiedSession();
    const { users } = useAccountNavigation("web");
    app(session, getEventBusAccount(), store.getState().eventBus.status);
    return (
      <section>
        <h1>Protected workspace</h1>
        {users && (
          <button
            onClick={users.onDisabled}
            data-identity={users.setupIdentity}
          >
            {users.mount} {users.projectId}{" "}
            {users.availability.status === "available"
              ? users.availability.resume
                ? "resume"
                : "setup"
              : "manage"}
          </button>
        )}
        {users?.availability.status === "available" && (
          <form
            action="v1/auth/enable"
            method="post"
            aria-label="First admin"
          />
        )}
      </section>
    );
  },
}));

vi.mock("../../features/DaemonDashboard", () => ({
  DaemonDashboardShell: function DashboardProbe() {
    const session = useVerifiedSession();
    const { users } = useAccountNavigation("web");
    app(session, getEventBusAccount(), store.getState().eventBus.status, users);
    return <h1>Dashboard</h1>;
  },
}));

const origin = window.location.origin;
const path = "/p/atlas/";
const whoami = `${origin}${path}v1/auth/whoami`;
const workspaces = `${origin}${path}v1/workspaces`;
const busUrl = "/v1/event-bus";
const dashboardBus = "/daemon/v1/event-bus";
const dashboard = {
  host: "web",
  engineServed: true,
  surface: "dashboard",
} as const;
const web = { host: "web", engineServed: true, surface: "workspace" } as const;
const off = { mode: "off", caller: { kind: "owner", account: null } };
const project = { projectId: "atlas", setupAllowed: false };
const signedOut = {
  mode: "on",
  caller: { kind: "unauthenticated" },
  ...project,
};
const member = { id: "u1", username: "alice", role: "user" };
const admin = { ...member, role: "admin" };
const user = { mode: "on", caller: { kind: "account", account: member } };
const owner = { mode: "on", caller: { kind: "owner", account: admin } };
const administrator = {
  mode: "on",
  caller: { kind: "account", account: admin },
};
const shareCode = "f".repeat(64);
const workspace = "Protected workspace";
const sessionChanged = "refact:browser-session-changed";
const fetchMock = vi.fn<typeof fetch>();
const bus = vi.fn();
const reload = vi.fn();
let info: unknown;
let replyWhoami: (() => Promise<Response>) | undefined;
let root: ReturnType<typeof renderApp> | undefined;
let host: HTMLElement;

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status });
}

function start(url = path, config: Partial<Config> = web) {
  window.history.replaceState(null, "", url);
  act(() => {
    root = renderApp(host, config);
  });
}

function revoke() {
  act(() => {
    store.dispatch(
      eventBusSlice.actions.statusChanged({
        status: "failed",
        error: { code: "unauthorized", message: "Session ended" },
      }),
    );
  });
}

function checkCount() {
  return fetchMock.mock.calls.filter(([url]) => url === whoami).length;
}

function authNotice() {
  fireEvent(
    window,
    new StorageEvent("storage", {
      key: sessionChanged,
      newValue: "opaque notification",
      storageArea: window.localStorage,
    }),
  );
}

function submitNatively(form: HTMLElement) {
  const submit = new Event("submit", { bubbles: true, cancelable: true });
  fireEvent(form, submit);
  expect(submit.defaultPrevented).toBe(false);
}

function expectClosed() {
  expect(screen.queryByText(workspace)).toBeNull();
  expect(getEventBusAccount()).toBeNull();
  expect(store.getState().eventBus.status).toBe("idle");
}

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  app.mockClear();
  bus.mockClear();
  reload.mockClear();
  vi.spyOn(window.location, "reload").mockImplementation(reload);
  info = { ...off, ...project };
  replyWhoami = undefined;
  fetchMock.mockReset().mockImplementation((url, init) => {
    if (url === busUrl || url === dashboardBus) {
      bus(getEventBusAccount(), init);
      return new Promise<Response>(() => undefined);
    }
    if (url === whoami || url === `${origin}/v1/auth/whoami`)
      return replyWhoami ? replyWhoami() : Promise.resolve(json(info));
    if (url === workspaces)
      return Promise.resolve(
        json({
          workspaces: [
            { id: "default", name: "Default", chat: "alpha" },
            { id: "team", name: "Team", chat: "beta" },
          ].map(({ id, name, chat }) => ({
            id,
            name,
            revision: 1,
            layout: {
              tabs: [`chat:${chat}`],
              activeTabId: `chat:${chat}`,
              groups: {},
            },
          })),
        }),
      );
    if (url === `${origin}/p/other/v1/auth/whoami`)
      return Promise.resolve(json({ ...user, ...project, projectId: "other" }));
    if (url === `${origin}${path}v1/auth/invite/test`)
      return Promise.resolve(json({ status: "ready", role: "admin" }));
    if (url === `${origin}${path}v1/auth/reset/test`)
      return Promise.resolve(json({ status: "ready", account: "alice" }));
    if (url === `${origin}${path}v1/shared/${shareCode}`)
      return Promise.resolve(
        json({ kind: "chat", mode: "snapshot", messages: [] }),
      );
    return Promise.resolve(json(null, 404));
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  act(() => root?.unmount());
  root = undefined;
  host.remove();
  store.dispatch(stopEventBus());
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.localStorage.removeItem(sessionChanged);
  window.sessionStorage.removeItem(`refact:native-auth-form:${path}`);
  window.history.replaceState(null, "", "/");
});

describe("browser workspace boot", () => {
  it("opens one bus when React yields between layout and StrictMode effect replay", async () => {
    window.history.replaceState(null, "", path);
    store.dispatch(updateConfig(web));
    info = { ...user, ...project };
    // Exhaust React's frame budget on commit, so a layout microtask runs
    // before React can flush passive effects and replay the mount.
    let now = performance.now();
    vi.spyOn(performance, "now").mockImplementation(() => now);
    act(() => {
      root = createRoot(host);
      root.render(
        <StrictMode>
          <Provider store={store}>
            <Profiler
              id="verification"
              onRender={() => {
                now += 16;
              }}
            >
              <BrowserWorkspace mount={path} dashboard={false}>
                <h1>{workspace}</h1>
              </BrowserWorkspace>
            </Profiler>
          </Provider>
        </StrictMode>,
      );
    });
    await screen.findByText(workspace);
    expect(bus).toHaveBeenCalledOnce();
    expect(
      fetchMock.mock.calls.find(([url]) => url === busUrl)?.[1]?.signal
        ?.aborted,
    ).toBe(false);
  });

  it("opens exactly one scoped SSE after verification, before the first workspace render", async () => {
    vi.stubGlobal("postIntellijMessage", vi.fn());
    vi.stubGlobal("__REFACT_MESSAGE_LISTENER__", true);
    info = { ...user, ...project };
    start(`${path}?query=other#/chat/abc`);
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(fetchMock.mock.calls.every(([url]) => url === whoami)).toBe(true);
    await screen.findByText(workspace);
    const account = { id: "u1", role: "user" };
    expect(bus).toHaveBeenCalledExactlyOnceWith(
      account,
      expect.objectContaining({
        credentials: "same-origin",
        headers: { Accept: "text/event-stream" },
      }),
    );
    expect(app).toHaveBeenNthCalledWith(1, user, account, "connecting");
    expect(screen.queryByRole("button")).toBeNull();
    act(() => window.history.replaceState(null, "", "#/settings"));
    expect(bus).toHaveBeenCalledOnce();
    act(() => window.history.pushState(null, "", "#/invite/test"));
    await screen.findByRole("form", { name: "Join Refact" });
    expectClosed();
    expect(
      fetchMock.mock.calls.find(([url]) => url === busUrl)?.[1]?.signal
        ?.aborted,
    ).toBe(true);
  });

  it("provides a verified admin with project Users and a scoped bus at /", async () => {
    info = { ...administrator, ...project };
    start("/", { ...web, surface: undefined });
    await screen.findByRole("button", { name: "/ atlas manage" });
    expect(app).toHaveBeenNthCalledWith(
      1,
      administrator,
      { id: "u1", role: "admin" },
      "connecting",
    );
    expect(bus).toHaveBeenCalledExactlyOnceWith(
      { id: "u1", role: "admin" },
      expect.anything(),
    );
  });

  it("uses the engine default workspace surface and the server's project at /", async () => {
    info = { ...off, ...project, setupAllowed: true };
    start("/", { ...web, surface: undefined });
    await screen.findByRole("button", { name: "/ atlas setup" });
    expect(bus).toHaveBeenCalledExactlyOnceWith(null, expect.anything());
    expect(app).toHaveBeenNthCalledWith(1, off, null, "connecting");
  });

  it("distinguishes resume from first-admin setup for the same off-mode owner", async () => {
    info = { ...off, ...project, resumeAllowed: true };
    start();
    const resume = await screen.findByRole("button", {
      name: "/p/atlas/ atlas resume",
    });
    act(() => root?.unmount());
    root = undefined;
    info = { ...off, ...project, setupAllowed: true };
    start();
    const setup = await screen.findByRole("button", {
      name: "/p/atlas/ atlas setup",
    });
    expect(setup.dataset.identity).toBeTruthy();
    expect(setup.dataset.identity).not.toBe(resume.dataset.identity);
  });

  it.each([
    off,
    { ...off, ...project },
    { ...off, projectId: null, setupAllowed: false },
  ])(
    "preserves off-mode without guessing setup permission: %j",
    async (value) => {
      info = value;
      start();
      await screen.findByText(workspace);
      expect(screen.queryByRole("button")).toBeNull();
      expect(bus).toHaveBeenCalledExactlyOnceWith(null, expect.anything());
    },
  );

  it.each([
    ["#/sign-in?error=invalid", "Sign in to Refact", "v1/auth/login"],
    ["#/invite/test", "Join Refact", "v1/auth/invite/test"],
    ["#/reset/test", "Choose a new password", "v1/auth/reset/test"],
  ])("shows only the native form at %s", async (hash, name, action) => {
    info = signedOut;
    start(path + hash);
    expect(await screen.findByRole("form", { name })).toHaveAttribute(
      "action",
      action,
    );
    if (hash.includes("invalid"))
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Wrong username or password.",
      );
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(bus).not.toHaveBeenCalled();
  });

  it("does not admit a session issued for a different project", async () => {
    info = { ...owner, ...project, projectId: "other" };
    start();
    await screen.findByText("Couldn't check your sign-in");
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(bus).not.toHaveBeenCalled();
  });

  it("opens anonymous shares without whoami, workspace, or bus, and checks on leaving", async () => {
    start(`${path}#/share/${shareCode}`);
    await screen.findByText("Shared chat");
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(
      fetchMock.mock.calls.every(
        ([url, init]) =>
          url === `${origin}${path}v1/shared/${shareCode}` &&
          init?.credentials === "omit",
      ),
    ).toBe(true);
    info = signedOut;
    act(() => window.history.pushState(null, "", "#/chat/abc"));
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expectClosed();
    expect(bus).not.toHaveBeenCalled();
  });

  it("does not grant access based on an IDE query alone", async () => {
    start(`${path}?refact_ide_bus=1`);
    await screen.findByRole("status", { name: "Waiting for the IDE…" });
    expectClosed();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(app).not.toHaveBeenCalled();
  });

  it("keeps non-engine-served web launches on the legacy path", async () => {
    start("/", { ...web, engineServed: false, dev: true });
    await screen.findByText(workspace);
    expect(app).toHaveBeenNthCalledWith(1, null, null, "connecting");
    expect(fetchMock.mock.calls.map(([url]) => url)).toEqual([busUrl]);
  });
});

describe("daemon dashboard boot", () => {
  it("checks whoami at the root and never starts a bus when signed out", async () => {
    info = { ...signedOut, projectId: null };
    start("/", dashboard);
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expect(
      fetchMock.mock.calls.every(([url]) => url === `${origin}/v1/auth/whoami`),
    ).toBe(true);
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(bus).not.toHaveBeenCalled();
  });

  it("admits verified admins to the dashboard without a Users project", async () => {
    info = { ...administrator, projectId: null, setupAllowed: false };
    start("/", dashboard);
    await screen.findByText("Dashboard");
    expect(app).toHaveBeenNthCalledWith(
      1,
      administrator,
      { id: "u1", role: "admin" },
      "connecting",
      null,
    );
    expect(fetchMock.mock.calls.at(-1)?.[0]).toBe(dashboardBus);
  });

  it("never subscribes a member to daemon data", async () => {
    info = { ...user, projectId: null, setupAllowed: false };
    start("/", dashboard);
    await screen.findByRole("alert");
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(bus).not.toHaveBeenCalled();
  });

  it("does not give the dashboard a project Users context; closes on identity loss", async () => {
    info = { ...owner, ...project };
    start("/", dashboard);
    await screen.findByText("Dashboard");
    expect(app).toHaveBeenNthCalledWith(1, owner, null, "connecting", null);
    expect(bus).toHaveBeenCalledOnce();
    expect(fetchMock.mock.calls.at(-1)?.[0]).toBe(dashboardBus);
    info = { ...signedOut, projectId: null };
    revoke();
    expectClosed();
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expect(screen.queryByText("Dashboard")).toBeNull();
    expect(bus).toHaveBeenCalledOnce();
  });
});

describe("browser workspace cache", () => {
  const projectInfo = { name: "atlas", projectRoot: "/repo/atlas" };
  const names = () =>
    selectNamedWorkspaces(store.getState()).map(({ name }) => name);
  const catalogCalls = () =>
    fetchMock.mock.calls.filter(
      ([url]) => typeof url === "string" && url.startsWith(workspaces),
    );

  function closeDocument() {
    act(() => root?.unmount());
    root = undefined;
    store.dispatch(accountChanged());
    store.dispatch(setCurrentProjectInfo({ name: "", projectRoot: null }));
  }

  afterEach(() => {
    closeDocument();
    localStorage.clear();
  });

  it.each([
    { kind: "off-mode owner", session: off },
    { kind: "signed-in member", session: user },
  ])(
    "isolates a cold local-only $kind from the same caller's synced layouts and tabs",
    async ({ session }) => {
      async function openDocument(workspaceSyncAllowed: boolean) {
        info = { ...session, ...project, workspaceSyncAllowed };
        start();
        await screen.findByText(workspace);
        act(() => {
          store.dispatch(setCurrentProjectInfo(projectInfo));
        });
      }

      await openDocument(true);
      await waitFor(() => expect(names()).toEqual(["Default", "Team"]));
      expect(catalogCalls()).toHaveLength(1);
      expect(loadPersistedChatTabs().openThreadIds).toEqual(["alpha", "beta"]);
      expect(sharedWorkspaceCacheState().imported).toBe(true);
      savePersistedActiveTab({ type: "chat", id: "alpha" });
      const account = getEventBusAccount();
      const synced = getProjectStorageNamespace();
      expect(synced).not.toBeNull();
      closeDocument();

      const reads = vi.spyOn(localStorage, "getItem");
      const writes = vi.spyOn(localStorage, "setItem");
      await openDocument(false);
      expect(getEventBusAccount()).toEqual(account);
      expect(names()).toEqual(["Default"]);
      expect(store.getState().workspace.tabs).toEqual([]);
      expect(selectOpenThreadIds(store.getState())).toEqual([]);
      expect(loadPersistedActiveTab()).toBeNull();
      expect(sharedWorkspaceCacheState().imported).toBe(false);
      expect(store.getState().workspaceSync.enabled).toBe(false);
      act(() => {
        store.dispatch(createWorkspace({ name: "Personal" }));
        store.dispatch(createChatWithId({ id: "local-chat" }));
      });
      savePersistedActiveTab({ type: "chat", id: "local-chat" });
      closeDocument();

      await openDocument(false);
      expect(names()).toEqual(["Default", "Personal"]);
      expect(store.getState().workspace.tabs).toEqual(["chat:local-chat"]);
      expect(selectOpenThreadIds(store.getState())).toEqual(["local-chat"]);
      expect(loadPersistedActiveTab()).toEqual({
        type: "chat",
        id: "local-chat",
      });
      fireEvent(window, new Event("pagehide"));
      closeDocument();
      expect(catalogCalls()).toHaveLength(1);
      const accesses = [...reads.mock.calls, ...writes.mock.calls];
      expect(
        accesses.filter(([key]) => key.startsWith(`refact:project:${synced}:`)),
      ).toEqual([]);
    },
  );
});

describe("workspace revalidation", () => {
  it("rechecks a returning tab without remounting or reconnecting for an unchanged account", async () => {
    info = { ...user, ...project };
    start();
    const view = await screen.findByText(workspace);
    const checks = checkCount();
    const freshSession = {
      ...user,
      caller: { kind: "account", account: { ...member, username: "alice2" } },
    };
    info = { ...freshSession, ...project };
    fireEvent.focus(window);
    await waitFor(() => expect(checkCount()).toBe(checks + 1));
    await waitFor(() =>
      expect(app).toHaveBeenLastCalledWith(
        freshSession,
        { id: "u1", role: "user" },
        "connecting",
      ),
    );
    expect(screen.getByText(workspace)).toBe(view);
    expect(bus).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });

  it("detects a replacement on visibility return if the inactive tab missed the notice", async () => {
    info = { ...user, ...project };
    const prior = Object.getOwnPropertyDescriptor(document, "visibilityState");
    let visibility: DocumentVisibilityState = "hidden";
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibility,
    });
    try {
      start();
      await screen.findByText(workspace);
      const checks = checkCount();
      info = { ...administrator, ...project };
      fireEvent(document, new Event("visibilitychange"));
      expect(checkCount()).toBe(checks);
      visibility = "visible";
      fireEvent(document, new Event("visibilitychange"));
      await waitFor(() => expect(reload).toHaveBeenCalledOnce());
      expectClosed();
      expect(bus).toHaveBeenCalledOnce();
    } finally {
      if (prior) Object.defineProperty(document, "visibilityState", prior);
      else Reflect.deleteProperty(document, "visibilityState");
    }
  });

  it("disconnects before verifying an auth hint and never starts a stream under a replacement account", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    const oldStream = fetchMock.mock.calls.find(([url]) => url === busUrl)?.[1]
      ?.signal;
    let finish: ((value: Response) => void) | undefined;
    replyWhoami = () =>
      new Promise((resolve) => {
        finish = resolve;
      });
    authNotice();
    expect(oldStream?.aborted).toBe(true);
    expect(bus).toHaveBeenCalledOnce();
    if (!finish) throw new Error("Expected a new whoami request");
    finish(json({ ...administrator, ...project }));
    await waitFor(() => expect(reload).toHaveBeenCalledOnce());
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
    expect(window.localStorage.getItem(sessionChanged)).toBeNull();
  });

  it("rechecks a reconnect before admitting another stream and closes when access was lost", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "connected" }),
      );
    });
    info = null;
    act(() => {
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "reconnecting" }),
      );
    });
    expect(
      fetchMock.mock.calls.find(([url]) => url === busUrl)?.[1]?.signal
        ?.aborted,
    ).toBe(true);
    await screen.findByText("Couldn't check your sign-in");
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });

  it("does not reload an off-mode document while the first-admin native POST is in flight", async () => {
    info = { ...off, ...project, setupAllowed: true };
    start();
    const enable = await screen.findByRole("form", { name: "First admin" });
    const checks = checkCount();
    submitNatively(enable);
    info = { ...owner, ...project };
    authNotice();
    revoke();
    expect(screen.getByRole("form", { name: "First admin" })).toBe(enable);
    expect(checkCount()).toBe(checks);
    expect(reload).not.toHaveBeenCalled();

    // Model the new document after the browser follows the POST redirect.
    act(() => root?.unmount());
    start();
    await screen.findByText(workspace);
    expect(window.localStorage.getItem(sessionChanged)).not.toBeNull();
    expect(reload).not.toHaveBeenCalled();
  });

  it.each([
    ["invite", "Join Refact"],
    ["reset", "Choose a new password"],
  ])(
    "rechecks before resuming from an inactive %s link",
    async (kind, name) => {
      info = { ...user, ...project };
      start();
      await screen.findByText(workspace);
      act(() => window.history.pushState(null, "", `#/${kind}/test`));
      await screen.findByRole("form", { name });
      expectClosed();
      app.mockClear();
      info = { ...administrator, ...project };
      act(() => window.history.replaceState(null, "", "#/chat/abc"));
      expectClosed();
      await waitFor(() => expect(reload).toHaveBeenCalledOnce());
      expect(app).not.toHaveBeenCalled();
      expect(bus).toHaveBeenCalledOnce();
    },
  );

  it("stays signed out if the session ends while an invite is open", async () => {
    info = { ...user, ...project };
    start(`${path}#/invite/test`);
    await screen.findByRole("form", { name: "Join Refact" });
    info = signedOut;
    act(() => window.history.pushState(null, "", "#/chat/abc"));
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expectClosed();
    expect(app).not.toHaveBeenCalled();
    expect(bus).not.toHaveBeenCalled();
  });

  it("checks again on restoration from the browser back-forward cache", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    info = signedOut;
    const restored = Object.assign(new Event("pageshow"), { persisted: true });
    fireEvent(window, restored);
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
  });

  it("does not reuse a daemon prefix on moving to another project", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    act(() => window.history.pushState(null, "", "/p/other/"));
    expect(
      fetchMock.mock.calls.filter(
        ([url]) => url === `${origin}/p/other/v1/auth/whoami`,
      ),
    ).toHaveLength(2);
    await waitFor(() => expect(reload).toHaveBeenCalledOnce());
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
  });

  it("rechecks after disable and only resumes in a new document", async () => {
    info = { ...owner, ...project };
    start();
    const disable = await screen.findByRole("button", {
      name: "/p/atlas/ atlas manage",
    });
    expect(app).toHaveBeenNthCalledWith(1, owner, null, "connecting");
    info = { ...off, ...project, resumeAllowed: true };
    fireEvent.click(disable);
    await waitFor(() => expect(reload).toHaveBeenCalledOnce());
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
  });

  it("closes the workspace immediately on revoked access and offers login after sign-out", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    info = signedOut;
    revoke();
    expectClosed();
    await screen.findByRole("form", { name: "Sign in to Refact" });
    expect(bus).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });

  it.each([
    [user, { ...user, caller: { kind: "account", account: admin } }],
    [
      user,
      {
        ...user,
        caller: { kind: "account", account: { ...member, id: "u2" } },
      },
    ],
    [off, owner],
    [
      { ...user, workspaceSyncAllowed: true },
      { ...user, workspaceSyncAllowed: false },
    ],
    [
      { ...user, workspaceSyncAllowed: false },
      { ...user, workspaceSyncAllowed: true },
    ],
    [
      { ...off, workspaceSyncAllowed: true },
      { ...off, workspaceSyncAllowed: false },
    ],
  ])(
    "does not reuse the old store across identity changes: %j → %j",
    async (first, second) => {
      info = { ...first, ...project };
      start();
      await screen.findByText(workspace);
      info = { ...second, ...project };
      revoke();
      await waitFor(() => expect(reload).toHaveBeenCalledOnce());
      expectClosed();
      expect(bus).toHaveBeenCalledOnce();
    },
  );

  it.each([false, true])(
    "keeps only verified account setup available when the project stream is refused (resume: %s)",
    async (resume) => {
      info = {
        ...off,
        ...project,
        setupAllowed: !resume,
        ...(resume && { resumeAllowed: true }),
      };
      start();
      await screen.findByText(workspace);
      revoke();
      const enable = await screen.findByRole("button", {
        name: "Turn on multi-user mode…",
      });
      expectClosed();
      expect(bus).toHaveBeenCalledOnce();
      fireEvent.click(enable);
      const dialog = screen.getByRole("dialog", {
        name: resume
          ? "Turn multi-user mode back on?"
          : "Create your admin account",
      });
      const form = dialog.querySelector("form");
      if (!form) throw new Error("Expected the project setup form");
      if (resume) {
        const field = form.querySelector('[name="action"]');
        expect(field).toHaveValue("resume");
        Object.defineProperty(form, "action", { value: field });
        submitNatively(form);
        expect(
          window.sessionStorage.getItem(`refact:native-auth-form:${path}`),
        ).toBe("enable");
      }
      expect(form.getAttribute("action")).toBe("v1/auth/enable");
    },
  );

  it("does not offer setup if rechecking the project withdraws permission", async () => {
    info = { ...off, ...project, setupAllowed: true };
    start();
    await screen.findByText(workspace);
    info = { ...off, ...project };
    revoke();
    await screen.findByRole("button", { name: "Reload" });
    expect(screen.queryByText("Turn on multi-user mode…")).toBeNull();
    expectClosed();
  });

  it("does not loop when a denied bus returns the same whoami session", async () => {
    info = { ...user, ...project };
    start();
    await screen.findByText(workspace);
    revoke();
    await screen.findByRole("button", { name: "Reload" });
    expectClosed();
    expect(bus).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });
});
