import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { WhoamiSession } from "../../../services/refact/authApi";
import { usersApi } from "../../../services/refact/usersApi";
import {
  cleanup,
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../../utils/test-utils";
import { provideSessionPermissions } from "../../Auth/AuthGate/authPermissions";
import {
  provideUsersNavigation,
  type UsersNavigationContext,
} from "../../Users/AccountNavigation";
import {
  PaneHeaderActions,
  PaneHeaderProvider,
  PaneSurfaceActivityProvider,
} from "../../Workspace/PaneHeaderContext";
import { NamedAccess } from "./NamedAccess";
import { SharedWith, SharingMarkers } from "./SharedWith";

const original = window.location.href;
const mount = "/p/atlas/";
const root = window.location.origin + mount + "v1/access/";
const project: UsersNavigationContext = {
  projectId: "atlas",
  mount,
  setupIdentity: "verified-atlas",
  onDisabled: vi.fn(),
  availability: { status: "unavailable" },
};
const admin = { id: "admin", username: "Admin", role: "admin" } as const;
const owner: WhoamiSession = {
  mode: "on",
  caller: { kind: "owner", account: admin },
};
const member: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "member", username: "Member", role: "user" },
  },
};
const off: WhoamiSession = {
  mode: "off",
  caller: { kind: "owner", account: null },
};
const network = vi.fn<typeof fetch>();
const people = (granted = false) =>
  Response.json({
    users: [
      { id: "member", username: "Member", granted, everything: false },
      { id: "all", username: "Everything", granted: true, everything: true },
      { id: "old", username: "Legacy", granted: false, everything: true },
    ],
  });
function scoped(child: React.ReactNode, session: WhoamiSession = owner) {
  return provideSessionPermissions(
    session,
    provideUsersNavigation(project, child),
  );
}

beforeEach(() => {
  window.history.replaceState(null, "", `${mount}?chat=private#/dashboard`);
  vi.stubGlobal(
    "fetch",
    network.mockReset().mockRejectedValue(new Error("Request not expected")),
  );
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", original);
});

describe("Named access", () => {
  it("shares a branch via its root and updates the popover only after successful writes", async () => {
    const chat = createDefaultChatState();
    const id = chat.current_thread_id;
    const runtime = chat.threads[id];
    runtime.snapshot_received = true;
    runtime.thread.root_chat_id = "root";
    runtime.thread.parent_id = "parent";
    runtime.thread.link_type = "branch";
    network
      .mockResolvedValueOnce(people())
      .mockResolvedValueOnce(new Response(null, { status: 204 }))
      .mockResolvedValueOnce(people(true))
      .mockResolvedValueOnce(new Response("not authorized", { status: 403 }));
    const { user, rerender } = render(scoped(<NamedAccess chatId={id} />), {
      preloadedState: {
        chat,
        config: { host: "web", lspPort: 0, themeProps: { appearance: "dark" } },
      },
    });
    const share = screen.getByRole("button", { name: "Share chat" });
    expect(
      screen.getByRole("button", { name: "Public link to this chat" }),
    ).toBeInTheDocument();
    await user.click(share);
    const toggle = await screen.findByRole("switch", { name: "Member" });
    expect(network.mock.calls[0][0]).toBe(`${root}items/chat%3Aroot`);
    expect(network.mock.calls[0][1]).toMatchObject({
      method: "GET",
      credentials: "same-origin",
      redirect: "error",
      cache: "no-store",
    });
    expect(screen.getByRole("switch", { name: "Everything" })).toBeDisabled();
    const legacy = screen.getByRole("switch", { name: "Legacy" });
    expect(legacy).toBeDisabled();
    expect(legacy).not.toBeChecked();
    expect(screen.getAllByText("Managed in Users")).toHaveLength(2);
    expect(toggle).not.toBeChecked();
    await user.click(toggle);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Member" })).toBeChecked(),
    );
    expect(network.mock.calls[1][0]).toBe(
      `${root}items/chat%3Aroot/users/member`,
    );
    expect(network.mock.calls[1][1]).toMatchObject({
      method: "PUT",
      body: JSON.stringify({ granted: true }),
    });
    expect(share).toHaveAttribute("title", "Shared with Member, Everything");
    await user.click(screen.getByRole("switch", { name: "Member" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not change access",
    );
    expect(screen.getByRole("switch", { name: "Member" })).toBeChecked();
    expect(network.mock.calls[3][1]?.body).toBe(
      JSON.stringify({ granted: false }),
    );
    rerender(scoped(<NamedAccess chatId={id} />, member));
    expect(screen.queryByText("Everything")).not.toBeInTheDocument();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    expect(network).toHaveBeenCalledTimes(4);
  });

  it("limits split pane controls to the active task and never queries inactive, unverified or member panes", async () => {
    const pane = (
      <PaneHeaderProvider>
        <PaneHeaderActions />
        <PaneSurfaceActivityProvider active={false}>
          <NamedAccess taskId="hidden" />
        </PaneSurfaceActivityProvider>
        <PaneSurfaceActivityProvider active>
          <NamedAccess taskId="board" />
        </PaneSurfaceActivityProvider>
      </PaneHeaderProvider>
    );
    const { rerender, user } = render(pane);
    rerender(scoped(pane, off));
    rerender(scoped(pane, member));
    expect(screen.queryByRole("button")).toBeNull();
    expect(network).not.toHaveBeenCalled();
    network
      .mockResolvedValueOnce(Response.json({ users: [{ id: "invalid" }] }))
      .mockResolvedValueOnce(people());
    rerender(
      scoped(pane, { mode: "on", caller: { kind: "account", account: admin } }),
    );
    await user.click(screen.getByRole("button", { name: "Share task" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not load sharing settings",
    );
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(
      await screen.findByRole("switch", { name: "Member" }),
    ).not.toBeChecked();
    expect(network.mock.calls.map(([url]) => url)).toEqual([
      `${root}items/task%3Aboard`,
      `${root}items/task%3Aboard`,
    ]);
  });

  it("issues one aggregate read for the list and refreshes after a sheet change without counting an owner or unknown-creator Everything grant", async () => {
    const view = (
      <SharingMarkers>
        <SharedWith item={{ kind: "chat", id: "root" }} />
        <SharedWith item={{ kind: "task", id: "old" }} />
      </SharingMarkers>
    );
    const choices = [
      { key: "chat:root", title: "Conversation", ownerAccountId: "member" },
      { key: "task:old", title: "Legacy" },
    ];
    network
      .mockResolvedValueOnce(
        Response.json({
          choices,
          grants: [
            {
              accountId: "member",
              grant: { mode: "selected", keys: ["chat:root"] },
            },
            { accountId: "all", grant: { mode: "everything" } },
            { accountId: "project", grant: { mode: "all_project" } },
          ],
        }),
      )
      .mockResolvedValueOnce(new Response(null, { status: 204 }))
      .mockResolvedValueOnce(Response.json({ choices, grants: [] }));
    const { rerender } = render(scoped(view, member));
    rerender(scoped(view, off));
    expect(network).not.toHaveBeenCalled();
    rerender(scoped(view));
    expect(await screen.findByText("Shared with 2")).toBeVisible();
    expect(screen.getByText("Shared with 1")).toBeVisible();
    expect(screen.getAllByText(/Shared with/)).toHaveLength(2);
    expect(network).toHaveBeenCalledTimes(1);
    expect(network.mock.calls[0][0]).toBe(`${root}users`);
    await usersApi(project, new AbortController().signal).saveAccess({
      projectId: "atlas",
      accountId: "all",
      grant: { mode: "selected", keys: [] },
    });
    await waitFor(() => expect(network).toHaveBeenCalledTimes(3));
    expect(network.mock.calls[2][0]).toBe(`${root}users`);
    expect(screen.queryByText(/Shared with/)).toBeNull();
  });
});
