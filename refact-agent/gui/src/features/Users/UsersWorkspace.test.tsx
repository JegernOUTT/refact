import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { WhoamiSession } from "../../services/refact/authApi";
import {
  act as rtlAct,
  fireEvent,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import type { AccountSummary, InviteSummary } from "./UsersPanel";
import { UsersWorkspace } from "./UsersWorkspace";
import type { UsersWorkspaceProps } from "./UsersWorkspace";

const act = rtlAct as typeof DomAct;
const initialHref = window.location.href;
const origin = window.location.origin;
const mount = "/p/atlas/";
const fetchMock = vi.fn<typeof fetch>();
const onDisabled = vi.fn<() => void>();
const admin: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "admin_id", username: "Ada", role: "admin" },
  },
};
const owner: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "owner",
    account: { id: "host_id", username: "Host", role: "admin" },
  },
};
const off: WhoamiSession = {
  mode: "off",
  caller: { kind: "owner", account: null },
};
const member: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "member_id", username: "Lin", role: "user" },
  },
};
const defaults: UsersWorkspaceProps = {
  session: admin,
  setupIdentity: "engine:atlas",
  projectId: "atlas",
  mount,
  availability: { status: "unavailable" },
  onDisabled,
};
const lin: AccountSummary = {
  id: "member_id",
  username: "Lin",
  role: "user",
  owner: false,
  access: null,
  lastActiveAt: null,
  capabilities: {
    changeRole: true,
    manageAccess: true,
    resetPassword: true,
    remove: true,
    signOutEverywhere: true,
  },
};
const ada: AccountSummary = {
  ...lin,
  id: "admin_id",
  username: "Ada",
  role: "admin",
};
const host: AccountSummary = {
  ...ada,
  id: "host_id",
  username: "Host",
  owner: true,
};
const people = [host, ada, lin];
const invite: InviteSummary = {
  id: "link_id",
  role: "user",
  uses: null,
  access: null,
  expiresAt: null,
};
const choices = [
  { key: "chat:notes", title: "Notes" },
  { key: "task:triage", title: "Triage" },
];
const secret = "one-time-code";
const expiresAt = 2_000_000_000_000;
const resetAction = "Create password reset link…";
const pointerCapture = Object.getOwnPropertyDescriptor(
  HTMLElement.prototype,
  "hasPointerCapture",
);
const releaseCapture = Object.getOwnPropertyDescriptor(
  HTMLElement.prototype,
  "releasePointerCapture",
);

beforeEach(() => {
  window.history.replaceState(null, "", `${mount}?chat=old#history`);
  HTMLElement.prototype.hasPointerCapture = () => false;
  HTMLElement.prototype.releasePointerCapture = () => undefined;
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
  onDisabled.mockClear();
});

afterEach(() => {
  for (const [key, descriptor] of [
    ["hasPointerCapture", pointerCapture],
    ["releasePointerCapture", releaseCapture],
  ] as const) {
    if (descriptor)
      Object.defineProperty(HTMLElement.prototype, key, descriptor);
    else Reflect.deleteProperty(HTMLElement.prototype, key);
  }
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

function response(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), { status });
}

function snapshot(
  accounts = people,
  invites: InviteSummary[] = [],
  grants: unknown[] = [],
) {
  fetchMock
    .mockResolvedValueOnce(response({ accounts }))
    .mockResolvedValueOnce(response({ invites }))
    .mockResolvedValueOnce(response({ choices, grants }));
}

function ok() {
  fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }));
}

function deferred<T>() {
  let resolve: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return {
    promise,
    finish: async (value: T) => {
      await act(async () => {
        resolve(value);
        await promise;
      });
    },
  };
}

function request(index: number, method: string, path: string, body?: unknown) {
  const [url, init] = fetchMock.mock.calls[index];
  expect(url).toBe(`${origin}${mount}v1/${path}`);
  expect(init).toMatchObject({
    method,
    credentials: "same-origin",
    mode: "same-origin",
    cache: "no-store",
    redirect: "error",
  });
  expect(init?.signal).toBeInstanceOf(AbortSignal);
  if (body === undefined) expect(init?.body).toBeUndefined();
  else {
    expect(init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(typeof init?.body).toBe("string");
    expect(JSON.parse(String(init?.body))).toEqual(body);
  }
}

function button(name: string) {
  return screen.getByRole("button", { name });
}

function tableButton(name: string | RegExp) {
  return within(screen.getByRole("table")).getByRole("button", { name });
}

async function openMenu(
  user: ReturnType<typeof render>["user"],
  action: string,
) {
  await screen.findByRole("table");
  await user.click(tableButton("More actions for Lin"));
  await user.click(screen.getByRole("menuitem", { name: action }));
}

function noSecret() {
  expect(document.body.innerHTML).not.toContain(secret);
  expect(window.location.href).not.toContain(secret);
  expect(JSON.stringify(fetchMock.mock.calls)).not.toContain(secret);
}

describe("UsersWorkspace", () => {
  it.each(["/", mount])(
    "only opens the verified native first-admin form at %s",
    async (path) => {
      window.history.replaceState(null, "", path);
      const props = { ...defaults, mount: path, session: off };
      const { rerender, user } = render(<UsersWorkspace {...props} />);
      expect(screen.queryByRole("switch")).toBeNull();
      const availability = {
        status: "available",
        setupIdentity: defaults.setupIdentity,
        mount: path,
      } as const;
      rerender(<UsersWorkspace {...props} availability={availability} />);
      await user.click(button("Turn on multi-user mode…"));
      const form = screen.getByLabelText("Username").closest("form");
      expect(form?.method).toBe("post");
      expect(form?.action).toBe(`${origin}${path}v1/auth/enable`);
      await user.type(screen.getByLabelText("Password"), "draft");
      rerender(
        <UsersWorkspace
          {...props}
          availability={availability}
          setupIdentity="other"
        />,
      );
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(screen.queryByRole("switch")).toBeNull();
      expect(fetchMock).not.toHaveBeenCalled();
    },
  );

  it("does not request or render privileged controls for members, anonymous sessions or mismatched mounts", () => {
    const { rerender } = render(
      <UsersWorkspace {...defaults} session={member} />,
    );
    expect(
      screen.getByText("Only admins can manage users"),
    ).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
    rerender(
      <UsersWorkspace
        {...defaults}
        session={{ mode: "on", caller: { kind: "unauthenticated" } }}
      />,
    );
    expect(screen.queryByRole("button")).toBeNull();
    rerender(<UsersWorkspace {...defaults} projectId="other" />);
    rerender(<UsersWorkspace {...defaults} mount="/" />);
    expect(screen.queryByRole("switch")).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("loads public links only on opening and can revoke a snapshot after its source disappears", async () => {
    const id = "8adc90f9-210b-499a-bdaf-d5dd2d59bd0e";
    snapshot();
    fetchMock
      .mockResolvedValueOnce(
        response({
          links: [
            { kind: "chat", id, targetId: "deleted-chat", mode: "snapshot" },
          ],
        }),
      )
      .mockResolvedValueOnce(response({ detail: secret }, 403));
    ok();
    const { user, rerender } = render(<UsersWorkspace {...defaults} />);
    const manage = await screen.findByRole("button", {
      name: "Manage public links",
    });
    expect(fetchMock).toHaveBeenCalledTimes(3);
    await user.click(manage);
    await screen.findByText("deleted-chat");
    request(3, "GET", "shares");
    const revoke = button("Revoke Chat · Snapshot · 8adc90f9");
    await user.click(revoke);
    expect(
      await screen.findByText(/Couldn’t revoke the link/),
    ).toBeInTheDocument();
    request(4, "DELETE", `shares/${id}`);
    noSecret();
    await user.click(revoke);
    expect(
      await screen.findByText("No active public links."),
    ).toBeInTheDocument();
    request(5, "DELETE", `shares/${id}`);
    rerender(<UsersWorkspace {...defaults} session={member} />);
    expect(screen.queryByRole("group", { name: "Public links" })).toBeNull();
    expect(fetchMock.mock.calls[3][1]?.signal?.aborted).toBe(true);
  });

  it("masks all self and owner actions and uses only server-authorized operations", async () => {
    snapshot([
      host,
      ada,
      {
        ...lin,
        capabilities: {
          changeRole: false,
          manageAccess: false,
          resetPassword: false,
          remove: false,
        },
      },
    ]);
    render(<UsersWorkspace {...defaults} />);
    const table = within(await screen.findByRole("table"));
    expect(table.queryByRole("button")).toBeNull();
    for (const name of ["Host", "Ada", "Lin"])
      expect(
        table.getByRole("combobox", { name: `Role for ${name}` }),
      ).toBeDisabled();
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("creates, copies, refreshes and revokes a server-issued invitation as owner", async () => {
    snapshot();
    fetchMock.mockResolvedValueOnce(
      response({ id: invite.id, code: secret }, 201),
    );
    snapshot(people, [invite]);
    ok();
    snapshot();
    const { user, store } = render(
      <UsersWorkspace {...defaults} session={owner} />,
    );
    const write = vi
      .spyOn(navigator.clipboard, "writeText")
      .mockResolvedValue(undefined);
    await user.click(
      await screen.findByRole("button", { name: "Invite people" }),
    );
    await user.click(screen.getByRole("checkbox", { name: "Chat: Notes" }));
    await user.click(button("Create link"));
    request(3, "POST", "users/invites", {
      projectId: "atlas",
      role: "user",
      uses: 1,
      expiry: "7d",
      access: { mode: "selected", keys: ["chat:notes"] },
    });
    const url = `${origin}${mount}#/invite/${secret}`;
    expect(await screen.findByLabelText("Invite link")).toHaveValue(url);
    await user.click(button("Copy link"));
    expect(write).toHaveBeenCalledExactlyOnceWith(url);
    expect(screen.getByText("Invite link copied.")).toBeInTheDocument();
    expect(JSON.stringify(store.getState())).not.toContain(secret);
    await user.click(button("Done"));
    noSecret();
    await user.click(
      await screen.findByRole("button", { name: "Revoke user invite link_id" }),
    );
    request(7, "DELETE", "users/invites/link_id");
    expect(
      await screen.findByText("No active invite links."),
    ).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(11);
  });

  it("discards a pending reset and ignores an earlier copy even when a new opening returns the same URL", async () => {
    window.history.replaceState(null, "", "/");
    snapshot();
    const pending = deferred<Response>();
    fetchMock
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValueOnce(response({ code: secret, expiresAt }, 201));
    snapshot();
    fetchMock.mockResolvedValueOnce(response({ code: secret, expiresAt }, 201));
    const { user, store, rerender } = render(
      <UsersWorkspace {...defaults} mount="/" />,
    );
    const oldCopy = deferred<undefined>();
    const newCopy = deferred<undefined>();
    const write = vi
      .spyOn(navigator.clipboard, "writeText")
      .mockReturnValueOnce(oldCopy.promise)
      .mockReturnValueOnce(newCopy.promise);
    await openMenu(user, resetAction);
    expect(screen.getByText("Creating the reset link…")).toBeInTheDocument();
    expect(fetchMock.mock.calls[3][0]).toBe(
      `${origin}/v1/users/member_id/reset-link`,
    );
    await user.click(button("Close"));
    expect(fetchMock.mock.calls[3][1]?.signal?.aborted).toBe(true);
    await openMenu(user, resetAction);
    const url = `${origin}/#/reset/${secret}`;
    expect(await screen.findByLabelText("Reset link")).toHaveValue(url);
    await pending.finish(response({ code: "earlier", expiresAt }, 201));
    expect(screen.getByLabelText("Reset link")).toHaveValue(url);
    await user.click(button("Copy link"));
    expect(write).toHaveBeenCalledExactlyOnceWith(url);
    await user.click(button("Done"));
    noSecret();
    await openMenu(user, resetAction);
    await user.click(button("Copy link"));
    await oldCopy.finish(undefined);
    expect(button("Copy link")).toBeDisabled();
    expect(screen.queryByText("Reset link copied.")).toBeNull();
    await newCopy.finish(undefined);
    expect(screen.getByText("Reset link copied.")).toBeInTheDocument();
    expect(JSON.stringify(store.getState())).not.toContain(secret);
    rerender(<UsersWorkspace {...defaults} mount="/" session={member} />);
    expect(screen.queryByRole("dialog")).toBeNull();
    noSecret();
  });

  it("keeps failed grant edits open and saves exact keys, using only the refreshed grant on reopen", async () => {
    snapshot(
      people,
      [],
      [{ accountId: "someone_else", grant: { mode: "everything" } }],
    );
    fetchMock.mockResolvedValueOnce(response({ message: secret }, 409));
    ok();
    snapshot(
      people,
      [],
      [
        {
          accountId: lin.id,
          grant: { mode: "selected", keys: ["task:triage"] },
        },
      ],
    );
    const { user } = render(<UsersWorkspace {...defaults} />);
    await screen.findByRole("table");
    const manage = () => tableButton(/^Manage access for Lin/);
    await user.click(manage());
    const notes = screen.getByRole("checkbox", { name: "Chat: Notes" });
    expect(notes).not.toBeChecked();
    await user.click(notes);
    await user.click(button("Save access"));
    expect(
      await screen.findByText("Couldn’t save access. Try again."),
    ).toBeInTheDocument();
    expect(notes).toBeChecked();
    noSecret();
    await user.click(button("Save access"));
    for (const index of [3, 4])
      request(index, "PUT", "access/users/member_id", {
        grant: { mode: "selected", keys: ["chat:notes"] },
      });
    await screen.findByRole("table");
    await user.click(manage());
    expect(
      screen.getByRole("checkbox", { name: "Task: Triage" }),
    ).toBeChecked();
    expect(
      screen.getByRole("checkbox", { name: "Chat: Notes" }),
    ).not.toBeChecked();
  });

  it("changes role, signs out all browsers and removes the stable target only after confirmation", async () => {
    const promoted = [host, ada, { ...lin, role: "admin" as const }];
    snapshot();
    ok();
    snapshot(promoted);
    ok();
    snapshot(promoted);
    ok();
    snapshot([host, ada]);
    const { user } = render(<UsersWorkspace {...defaults} />);
    const role = () =>
      within(screen.getByRole("table")).getByRole("combobox", {
        name: "Role for Lin",
      });
    await screen.findByRole("table");
    await user.click(role());
    await user.click(screen.getByRole("option", { name: "Admin" }));
    request(3, "PATCH", "users/member_id", { role: "admin" });
    await screen.findByRole("table");
    expect(role()).toHaveTextContent("Admin");
    await openMenu(user, "Sign out everywhere");
    request(7, "POST", "users/member_id/sign-out-everywhere");
    await openMenu(user, "Remove Lin…");
    expect(fetchMock).toHaveBeenCalledTimes(11);
    await user.click(button("Cancel"));
    expect(fetchMock).toHaveBeenCalledTimes(11);
    await openMenu(user, "Remove Lin…");
    await user.click(
      within(screen.getByRole("alertdialog")).getByRole("button", {
        name: "Remove",
      }),
    );
    request(11, "DELETE", "users/member_id");
    expect(
      within(await screen.findByRole("table")).queryByText("Lin"),
    ).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(15);
  });

  it("keeps mode on for a refusal and awaits a verified 204 before handing off a recheck", async () => {
    snapshot();
    fetchMock.mockResolvedValueOnce(response({ message: secret }, 403));
    const pending = deferred<Response>();
    fetchMock.mockReturnValueOnce(pending.promise);
    const { user } = render(<UsersWorkspace {...defaults} />);
    const toggle = await screen.findByRole("switch");
    await user.click(toggle);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn’t turn off multi-user mode",
    );
    expect(toggle).toHaveAttribute("aria-checked", "true");
    noSecret();
    await user.click(toggle);
    request(4, "POST", "auth/disable");
    expect(toggle).toBeDisabled();
    expect(onDisabled).not.toHaveBeenCalled();
    await pending.finish(new Response(null, { status: 204 }));
    expect(onDisabled).toHaveBeenCalledOnce();
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.queryByText("Off")).toBeNull();
  });

  it("rejects an incomplete grant list and reloads after a server refusal without optimistic removal", async () => {
    fetchMock
      .mockResolvedValueOnce(response({ accounts: people }))
      .mockResolvedValueOnce(response({ invites: [] }))
      .mockResolvedValueOnce(response({ choices }));
    snapshot(people, [invite]);
    fetchMock.mockResolvedValueOnce(response({ message: secret }, 403));
    snapshot(people, [invite]);
    const { user } = render(<UsersWorkspace {...defaults} />);
    await screen.findByText("Couldn’t load users");
    expect(screen.queryByRole("table")).toBeNull();
    await user.click(button("Try again"));
    await user.click(await screen.findByRole("button", { name: /^Revoke/ }));
    expect(
      await screen.findByText(/Couldn’t confirm the change/),
    ).toBeInTheDocument();
    noSecret();
    await user.click(button("Try again"));
    expect(
      await screen.findByRole("button", { name: /^Revoke/ }),
    ).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(10);
  });

  it("cancels a pending invite on viewer change and never restores its result", async () => {
    snapshot();
    const pending = deferred<Response>();
    fetchMock.mockReturnValueOnce(pending.promise);
    snapshot();
    snapshot();
    const { user, rerender } = render(<UsersWorkspace {...defaults} />);
    await user.click(
      await screen.findByRole("button", { name: "Invite people" }),
    );
    await user.click(button("Create link"));
    rerender(<UsersWorkspace {...defaults} session={owner} />);
    expect(fetchMock.mock.calls[3][1]?.signal?.aborted).toBe(true);
    await screen.findByRole("table");
    rerender(<UsersWorkspace {...defaults} />);
    await user.click(
      await screen.findByRole("button", { name: "Invite people" }),
    );
    await pending.finish(response({ id: invite.id, code: secret }, 201));
    expect(button("Create link")).toBeEnabled();
    noSecret();
  });

  it("aborts old snapshots on identity change and drops displayed links on mount navigation", async () => {
    const pending = deferred<Response>();
    fetchMock
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValueOnce(response({ invites: [] }))
      .mockResolvedValueOnce(response({ choices, grants: [] }));
    snapshot();
    fetchMock.mockResolvedValueOnce(response({ code: secret, expiresAt }, 201));
    const { rerender, user } = render(<UsersWorkspace {...defaults} />);
    rerender(<UsersWorkspace {...defaults} setupIdentity="other-engine" />);
    expect(fetchMock.mock.calls[0][1]?.signal?.aborted).toBe(true);
    await screen.findByRole("table");
    await pending.finish(response({ accounts: [] }));
    await openMenu(user, resetAction);
    request(6, "POST", "users/member_id/reset-link");
    expect(await screen.findByLabelText("Reset link")).toHaveValue(
      `${origin}${mount}#/reset/${secret}`,
    );
    window.history.replaceState(null, "", "/p/north/");
    fireEvent(window, new Event("popstate"));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    noSecret();
    snapshot([host, ada]);
    rerender(
      <UsersWorkspace
        {...defaults}
        projectId="north"
        mount="/p/north/"
        setupIdentity="engine:north"
      />,
    );
    expect(
      within(await screen.findByRole("table")).queryByText("Lin"),
    ).toBeNull();
    expect(fetchMock.mock.calls[7][0]).toBe(`${origin}/p/north/v1/users`);
  });
});
