import { http, HttpResponse } from "msw";
import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { setUpStore } from "../../app/store";
import { Toolbar } from "../../components/Toolbar/Toolbar";
import { useAppSelector } from "../../hooks/useAppSelector";
import type { WhoamiSession } from "../../services/refact/authApi";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { server } from "../../utils/mockServer";
import {
  act as rtlAct,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { App, InnerApp, WorkspacePage } from "../App";
import { setIsAuthError } from "../Errors/errorsSlice";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import type { Config } from "../Config/configSlice";
import { push, selectCurrentPage, type Page } from "../Pages/pagesSlice";
import { SETTINGS_SECTIONS, settingsSectionToPage } from "../Settings";
import {
  provideUsersNavigation,
  type UsersNavigationContext,
} from "./AccountNavigation";

const act = rtlAct as typeof DomAct;
const initialHref = window.location.href;
const network = vi.fn<typeof fetch>();
const onDisabled = vi.fn<() => void>();
const admin = { id: "a", username: "Ada", role: "admin" } as const;
const administrator: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: admin },
};
const owner: WhoamiSession = {
  mode: "on",
  caller: { kind: "owner", account: { ...admin, id: "o", username: "Host" } },
};
const memberAccount = { ...admin, role: "user" } as const;
const member: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: memberAccount },
};
const anonymous: WhoamiSession = {
  mode: "on",
  caller: { kind: "unauthenticated" },
};
const off: WhoamiSession = {
  mode: "off",
  caller: { kind: "owner", account: null },
};
const root: UsersNavigationContext = {
  mount: "/",
  projectId: "atlas",
  setupIdentity: "engine:atlas",
  availability: { status: "unavailable" },
  onDisabled,
};
const project = { ...root, mount: "/p/atlas/" };
const available = {
  status: "available",
  mount: "/",
  setupIdentity: root.setupIdentity,
} as const;
const config = {
  host: "web",
  lspPort: 8001,
  themeProps: { appearance: "dark" },
} as const;

function snapshot(username = "Ada") {
  const person = {
    ...admin,
    username,
    owner: false,
    access: null,
    lastActiveAt: null,
    capabilities: {
      resetPassword: true,
      remove: true,
      changeRole: true,
      manageAccess: true,
    },
  };
  network
    .mockResolvedValueOnce(
      Response.json({
        accounts: [
          { ...person, id: "o", username: "Host", owner: true },
          person,
        ],
      }),
    )
    .mockResolvedValueOnce(Response.json({ invites: [] }))
    .mockResolvedValueOnce(Response.json({ choices: [], grants: [] }));
}

function SelectedPage() {
  const page = useAppSelector(selectCurrentPage);
  if (!page) throw new Error("Empty page stack");
  return page.name === "history" ? (
    <Toolbar activeTab={{ type: "dashboard" }} />
  ) : (
    <WorkspacePage page={page} />
  );
}

function tree(
  session: WhoamiSession | null,
  context: UsersNavigationContext | null,
) {
  const child = context ? (
    provideUsersNavigation(context, <SelectedPage />)
  ) : (
    <SelectedPage />
  );
  return session ? provideSessionPermissions(session, child) : child;
}

function open(
  session: WhoamiSession | null,
  context: UsersNavigationContext | null,
  page?: Page,
  host: Config["host"] = "web",
) {
  return render(tree(session, context), {
    preloadedState: {
      config: { ...config, host },
      pages: page ? [{ name: "history" }, page] : [{ name: "history" }],
    },
  });
}

async function menu(user: ReturnType<typeof open>["user"]) {
  await user.click(screen.getByRole("button", { name: "Menu" }));
  return within(await screen.findByRole("menu"));
}

beforeEach(() => {
  window.history.replaceState(null, "", "/");
  network.mockReset().mockRejectedValue(new Error("Unexpected request"));
  onDisabled.mockClear();
  vi.stubGlobal("fetch", network);
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe("Users navigation", () => {
  it.each([
    { session: owner, context: root, viewer: "Host" },
    { session: administrator, context: project, viewer: "Ada" },
  ])(
    "opens the real page for $viewer at $context.mount and goes Back",
    async ({ session, context, viewer }) => {
      window.history.replaceState(null, "", context.mount);
      snapshot();
      const { user, store } = open(session, context);
      const items = await menu(user);
      expect(
        items
          .getAllByRole("menuitem")
          .slice(0, 2)
          .map((item) => item.textContent?.trim()),
      ).toEqual(["Settings", "Users"]);
      expect(network).not.toHaveBeenCalled();
      await user.click(items.getByRole("menuitem", { name: "Users" }));
      expect(store.getState().pages).toEqual([
        { name: "history" },
        { name: "users" },
      ]);
      const table = within(await screen.findByRole("table"));
      expect(table.getByText("You").closest("tr")).toHaveTextContent(viewer);
      expect(network.mock.calls.map(([url]) => url)).toEqual(
        ["users", "users/invites", "access/users"].map(
          (path) => `${window.location.origin}${context.mount}v1/${path}`,
        ),
      );
      await user.click(screen.getByRole("button", { name: "Back" }));
      expect(store.getState().pages).toEqual([{ name: "history" }]);
      expect(screen.queryByRole("table")).toBeNull();
      expect(screen.getByRole("button", { name: "Menu" })).toBeVisible();
    },
  );

  it.each([root, project])(
    "opens only matching verified Off setup at $mount",
    async (context) => {
      window.history.replaceState(null, "", context.mount);
      const eligible = {
        ...context,
        availability: { ...available, mount: context.mount },
      };
      const { user, rerender } = open(off, eligible);
      await user.click(
        (await menu(user)).getByRole("menuitem", { name: "Users" }),
      );
      await user.click(
        screen.getByRole("button", { name: "Turn on multi-user mode…" }),
      );
      const dialog = screen.getByRole("dialog", {
        name: "Create your admin account",
      });
      expect(dialog.querySelector("form")?.action).toBe(
        `${window.location.origin}${context.mount}v1/auth/enable`,
      );
      rerender(tree(off, { ...eligible, setupIdentity: "different" }));
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This page is unavailable",
      );
      expect(network).not.toHaveBeenCalled();
    },
  );

  it.each([
    { name: "no session", session: null, context: root },
    { name: "signed out", session: anonymous, context: root },
    { name: "ordinary user", session: member, context: root },
    { name: "no trusted context", session: owner, context: null },
    { name: "unavailable Off setup", session: off, context: root },
    {
      name: "setup mount mismatch",
      session: off,
      context: {
        ...root,
        availability: { ...available, mount: project.mount },
      },
    },
    {
      name: "setup identity mismatch",
      session: administrator,
      context: {
        ...root,
        availability: { ...available, setupIdentity: "other" },
      },
    },
    { name: "stale project mount", session: owner, context: project },
    {
      name: "empty identity",
      session: administrator,
      context: { ...root, setupIdentity: " " },
    },
    {
      name: "invalid project",
      session: owner,
      context: { ...root, projectId: ".." },
    },
    ...(["ide", "vscode", "jetbrains"] as const).map((host) => ({
      name: host,
      host,
      session: administrator,
      context: root,
    })),
  ])(
    "refuses both menu and direct Users navigation with $name",
    async (scenario) => {
      const { session, context } = scenario;
      const { user, store } = open(
        session,
        context,
        { name: "users" },
        "host" in scenario ? scenario.host : "web",
      );
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This page is unavailable",
      );
      expect(screen.queryByRole("heading", { name: "Users" })).toBeNull();
      await user.click(screen.getByRole("button", { name: "Back" }));
      expect(store.getState().pages).toEqual([{ name: "history" }]);
      expect(
        (await menu(user)).queryByRole("menuitem", { name: "Users" }),
      ).toBeNull();
      expect(network).not.toHaveBeenCalled();
    },
  );

  it("drops old account data on host, mount and role changes", async () => {
    snapshot();
    const { rerender } = open(administrator, root, { name: "users" });
    expect(await screen.findByRole("table")).toHaveTextContent("Ada");
    snapshot("New snapshot");
    rerender(tree(administrator, { ...root, setupIdentity: "second-engine" }));
    expect(screen.queryByText("Ada")).toBeNull();
    expect(await screen.findByRole("table")).toHaveTextContent("New snapshot");
    window.history.replaceState(null, "", project.mount);
    rerender(tree(administrator, { ...project, projectId: "other" }));
    expect(screen.queryByText("New snapshot")).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "This page is unavailable",
    );
    expect(network).toHaveBeenCalledTimes(6);
    snapshot("Project snapshot");
    rerender(tree(administrator, project));
    expect(await screen.findByRole("table")).toHaveTextContent(
      "Project snapshot",
    );
    rerender(tree(member, project));
    expect(screen.queryByText("Project snapshot")).toBeNull();
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "This page is unavailable",
    );
    expect(network).toHaveBeenCalledTimes(9);
  });

  it("hands a successful disable back to the trusted host, not a refusal", async () => {
    snapshot();
    network
      .mockResolvedValueOnce(new Response(null, { status: 403 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    const { user } = open(administrator, root, { name: "users" });
    const toggle = await screen.findByRole("switch", {
      name: "Multi-user mode",
    });
    await user.click(toggle);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn’t turn off",
    );
    expect(onDisabled).not.toHaveBeenCalled();
    await user.click(toggle);
    await waitFor(() => expect(onDisabled).toHaveBeenCalledOnce());
    expect(network).toHaveBeenLastCalledWith(
      `${window.location.origin}/v1/auth/disable`,
      expect.objectContaining({ method: "POST" }),
    );
    expect(screen.queryByRole("switch")).toBeNull();
  });
});

const restricted: Page[] = [
  ...SETTINGS_SECTIONS.map((section) => settingsSectionToPage(section.id)),
  { name: "mcp marketplace" },
  { name: "skills marketplace" },
  { name: "commands marketplace" },
  { name: "subagents marketplace" },
  { name: "performance" },
  { name: "refact daemon" },
  { name: "stats dashboard" },
  { name: "bug report" },
];

describe("App workspace page permissions", () => {
  it("keeps all workspace effects behind the wrapper even when it returns null", () => {
    const wrapWorkspace = vi.fn(() => null);
    const { container } = render(<App wrapWorkspace={wrapWorkspace} />);
    expect(wrapWorkspace).toHaveBeenCalled();
    expect(container.querySelector('[data-element="app-root"]')).toBeNull();
    expect(screen.queryByTestId("daemon-dashboard-shell")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(network).not.toHaveBeenCalled();
  });

  it.each([member, anonymous])(
    "prevents a member or signed-out session from mounting the daemon dashboard",
    (session) => {
      render(provideSessionPermissions(session, <InnerApp />), {
        preloadedState: { config: { ...config, surface: "dashboard" } },
      });
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This page is unavailable",
      );
      expect(screen.queryByTestId("daemon-dashboard-shell")).toBeNull();
      expect(network).not.toHaveBeenCalled();
    },
  );

  it("boots members with live public capabilities only, never on an auth error", async () => {
    vi.unstubAllGlobals();
    const bus = catalogEventBus({
      "catalog.caps": {
        schema_version: 1,
        sections: { caps: STUB_CAPS_RESPONSE },
      },
    });
    const store = setUpStore({
      config: {
        ...config,
        backendReady: true,
        connectionStatus: "ready",
        lspUrl: "http://127.0.0.1:8001",
      },
    });
    store.dispatch(startEventBus());
    const view = render(provideSessionPermissions(member, <InnerApp />), {
      store,
    });
    try {
      expect(
        screen.queryByRole("button", { name: "Open daemon diagnostics" }),
      ).toBeNull();
      expect(
        await screen.findByRole("toolbar", { name: "Workspace toolbar" }),
      ).toBeVisible();
      expect(selectCurrentPage(store.getState())).toEqual({ name: "history" });
      const topics = bus.controls.flatMap((control) =>
        (control.replace ?? []).map(({ topic }) => topic),
      );
      expect(topics).toContain("catalog.caps");
      expect(topics).not.toContain("worker.health");
      expect(topics).not.toContain("provider.catalog");
      expect(topics).not.toContain("provider.readiness");
      act(() => {
        store.dispatch(setIsAuthError(true));
        store.dispatch(push({ name: "login page" }));
      });
      await screen.findByRole("heading", { name: "Workspace access denied" });
      expect(selectCurrentPage(store.getState())).toEqual({
        name: "login page",
      });
      expect(screen.queryByRole("button", { name: "Continue" })).toBeNull();
      expect(
        screen.queryByRole("toolbar", { name: "Workspace toolbar" }),
      ).toBeNull();
      act(() => {
        store.dispatch(setIsAuthError(false));
      });
      expect(
        await screen.findByRole("toolbar", { name: "Workspace toolbar" }),
      ).toBeVisible();
      expect(selectCurrentPage(store.getState())).toEqual({ name: "history" });
      expect(
        screen.queryByRole("heading", { name: "Set Up Providers" }),
      ).toBeNull();
    } finally {
      view.unmount();
      store.dispatch(stopEventBus());
    }
  });

  it("requires current caps and drops the member workspace immediately on bus revocation", async () => {
    vi.unstubAllGlobals();
    server.use(
      http.get("*/v1/workspaces", () =>
        HttpResponse.json({ workspaces: [], defaultUnavailable: true }),
      ),
    );
    const bus = catalogEventBus({
      "catalog.caps": {
        schema_version: 1,
        sections: { caps: { status: "unavailable" } },
      },
      "codeintel.status": {
        nodes: [{ id: "project", node_type: "doc", label: "Project notes" }],
        edges: [],
      },
    });
    const store = setUpStore({
      config: { ...config, engineServed: true, surface: "workspace" },
    });
    setEventBusAccount(memberAccount);
    store.dispatch(startEventBus());
    const view = render(
      provideSessionPermissions(
        { ...member, workspaceSyncAllowed: true },
        <InnerApp />,
      ),
      { store },
    );
    try {
      const retry = await screen.findByRole("button", { name: "Retry" });
      expect(screen.queryByRole("toolbar")).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Open daemon diagnostics" }),
      ).toBeNull();
      await view.user.click(retry);
      await waitFor(() =>
        expect(
          bus.controls.flatMap(
            ({ reset }) => reset?.map(({ topic }) => topic) ?? [],
          ),
        ).toEqual(["catalog.caps"]),
      );
      act(() => {
        bus.update("catalog.caps", {
          schema_version: 1,
          section: "caps",
          value: STUB_CAPS_RESPONSE,
        });
      });
      await screen.findByRole("toolbar", { name: "Workspace toolbar" });
      expect(store.getState().workspaceSync).toMatchObject({
        ready: true,
        defaultUnavailable: true,
      });
      act(() => {
        store.dispatch(push({ name: "knowledge graph" }));
      });
      await screen.findByRole("button", { name: /Project notes/ });
      act(() => bus.revoke());
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("failed"),
      );
      expect(screen.queryByRole("tab", { name: "Memories" })).toBeNull();
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Workspace access denied",
      );
    } finally {
      view.unmount();
      store.dispatch(stopEventBus());
      setEventBusAccount(null);
    }
  });

  it("offers admins the workspace daemon link without host controls", () => {
    open(administrator, root, { name: "refact daemon" });
    expect(
      screen.getByRole("link", { name: "Open daemon dashboard" }),
    ).toBeVisible();
    expect(screen.queryByText("Restart daemon")).toBeNull();
    expect(screen.queryByText("Shutdown daemon")).toBeNull();
    expect(network).not.toHaveBeenCalled();
  });

  it.each(restricted)(
    "blocks direct $name without mounting its content",
    (page) => {
      open(member, root, page);
      expect(screen.getByRole("alert")).toHaveTextContent(
        "This page is unavailable",
      );
      expect(
        screen
          .getAllByRole("button")
          .map((button) => button.textContent?.trim()),
      ).toEqual(["Back"]);
      expect(network).not.toHaveBeenCalled();
    },
  );

  it.each([
    {
      label: "Knowledge",
      page: "knowledge graph",
      role: "tab",
      name: "Memories",
    },
    {
      label: "Code Intelligence",
      page: "code intel",
      role: "heading",
      name: "Code Intelligence",
    },
  ])(
    "preserves the member’s $label read path",
    async ({ label, page, role, name }) => {
      const { user, store } = open(member, root);
      await user.click(
        (await menu(user)).getByRole("menuitem", { name: label }),
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: page });
      expect(await screen.findByRole(role, { name })).toBeVisible();
    },
  );

  it("unmounts a previously selected settings page on role loss", () => {
    const { rerender } = open(administrator, root, {
      name: "general settings",
    });
    expect(screen.getByRole("heading", { name: "General" })).toBeVisible();
    rerender(tree(member, root));
    expect(screen.queryByText("Appearance")).toBeNull();
    expect(screen.queryByText("Providers")).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "This page is unavailable",
    );
  });
});
