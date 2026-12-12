import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  act as rtlAct,
  render,
  screen,
  within,
} from "../../../utils/test-utils";
import { UsersPanel } from "./UsersPanel";
import type { UsersPanelProps } from "./UsersPanel";
import type {
  AccountCapabilities,
  AccountSummary,
  InviteSummary,
  UsersPanelState,
  UsersViewer,
} from "./types";

const act = rtlAct as typeof DomAct;

HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.releasePointerCapture = () => undefined;

const NOW = Date.UTC(2026, 11, 11, 12, 0, 0);
const HOUR = 3_600_000;
const EXPIRES = Date.UTC(2026, 11, 17, 12, 0, 0);

const ALLOWED: AccountCapabilities = {
  changeRole: true,
  resetPassword: true,
  remove: true,
  manageAccess: true,
};

const DENIED: AccountCapabilities = {
  changeRole: false,
  resetPassword: false,
  remove: false,
  manageAccess: false,
};

const OWNER: AccountSummary = {
  id: "6b1f0c9a2d8e4f7a9c3b5d1e0f2a4c6e",
  username: "svakhreev",
  role: "admin",
  owner: true,
  access: { kind: "everything" },
  lastActiveAt: NOW - 30_000,
  capabilities: ALLOWED,
};

const OLGA: AccountSummary = {
  id: "0d4c8e2f6a1b3c5d7e9f0a2b4c6d8e1f",
  username: "olga",
  role: "admin",
  owner: false,
  access: { kind: "everything" },
  lastActiveAt: NOW - 2 * HOUR,
  capabilities: ALLOWED,
};

const MARIA: AccountSummary = {
  id: "9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b",
  username: "maria.k",
  role: "user",
  owner: false,
  access: { kind: "selected", chats: 3, tasks: 1 },
  lastActiveAt: NOW - 26 * HOUR,
  capabilities: ALLOWED,
};

const DMITRY: AccountSummary = {
  id: "3a5c7e9b1d2f4a6c8e0b2d4f6a8c0e2a",
  username: "dmitry",
  role: "user",
  owner: false,
  access: { kind: "selected", chats: 0, tasks: 0 },
  lastActiveAt: null,
  capabilities: ALLOWED,
};

const ACCOUNTS = [OWNER, OLGA, MARIA, DMITRY];

const INVITES: InviteSummary[] = [
  {
    id: "inv_7q2m",
    role: "user",
    access: { kind: "selected", chats: 2, tasks: 0 },
    uses: { used: 0, limit: 1 },
    expiresAt: EXPIRES,
  },
  {
    id: "inv_9ftb",
    role: "admin",
    access: { kind: "everything" },
    uses: { used: 3, limit: 10 },
    expiresAt: "never",
  },
  {
    id: "inv_k3mx",
    role: "user",
    access: null,
    uses: null,
    expiresAt: null,
  },
];

const ON_STATE: UsersPanelState = {
  status: "on",
  accounts: ACCOUNTS,
  invites: INVITES,
};

const OWNER_VIEWER: UsersViewer = { kind: "owner", accountId: OWNER.id };
const ADMIN_VIEWER: UsersViewer = {
  kind: "account",
  accountId: OLGA.id,
  role: "admin",
};
const USER_VIEWER: UsersViewer = {
  kind: "account",
  accountId: MARIA.id,
  role: "user",
};

function renderPanel(overrides: Partial<UsersPanelProps> = {}) {
  const handlers = {
    onRetry: vi.fn(),
    onInvite: vi.fn(),
    onRequestEnable: vi.fn(),
    onRequestDisable: vi.fn(),
    onChangeRole: vi.fn(),
    onResetPassword: vi.fn(),
    onRemove: vi.fn(),
    onManageAccess: vi.fn(),
    onRevokeInvite: vi.fn(),
  };
  const props: UsersPanelProps = {
    viewer: ADMIN_VIEWER,
    state: ON_STATE,
    modeRequest: { status: "idle" },
    ...handlers,
    ...overrides,
  };
  const view = render(<UsersPanel {...props} />);
  return { ...view, handlers, props };
}

function expectNoCalls(handlers: Record<string, ReturnType<typeof vi.fn>>) {
  for (const handler of Object.values(handlers)) {
    expect(handler).not.toHaveBeenCalled();
  }
}

function rowFor(username: string): HTMLElement {
  const row = within(screen.getByRole("table"))
    .getByText(username)
    .closest("tr");
  if (!row) throw new Error(`No table row for ${username}`);
  return row;
}

function roleCell(username: string): HTMLElement {
  const cell = within(rowFor(username))
    .getByRole("combobox", { name: `Role for ${username}` })
    .closest("td");
  if (!cell) throw new Error(`No role cell for ${username}`);
  return cell;
}

function actionsButton(username: string) {
  return within(rowFor(username)).getByRole("button", {
    name: `More actions for ${username}`,
  });
}

function removalDialog(username: string): HTMLElement {
  return screen.getByRole("alertdialog", { name: `Remove ${username}?` });
}

async function openRemoval(
  user: ReturnType<typeof renderPanel>["user"],
  username: string,
): Promise<HTMLElement> {
  await user.click(actionsButton(username));
  await user.click(
    screen.getByRole("menuitem", { name: `Remove ${username}…` }),
  );
  return removalDialog(username);
}

function removalDescription(username: string): string {
  return `${username} loses access right away and needs a new invite to come back. Their messages stay in chats with their name.`;
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(NOW);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("UsersPanel", () => {
  it("signs out only an eligible row with an explicit capability and handler", async () => {
    const onSignOutEverywhere = vi.fn();
    const accounts = ACCOUNTS.map((account) => ({
      ...account,
      capabilities: { ...DENIED, signOutEverywhere: true },
    }));
    const { user, props, rerender } = renderPanel({
      state: { ...ON_STATE, accounts },
    });
    expect(screen.queryByRole("button", { name: /^More actions/ })).toBeNull();
    rerender(
      <UsersPanel {...props} onSignOutEverywhere={onSignOutEverywhere} />,
    );
    for (const name of [OWNER.username, OLGA.username]) {
      expect(within(rowFor(name)).queryByRole("button")).toBeNull();
    }
    await user.click(actionsButton(MARIA.username));
    await user.click(
      screen.getByRole("menuitem", { name: "Sign out everywhere" }),
    );
    expect(onSignOutEverywhere).toHaveBeenCalledExactlyOnceWith(MARIA.id);
    for (const capabilities of [
      DENIED,
      { ...DENIED, signOutEverywhere: false },
    ]) {
      rerender(
        <UsersPanel
          {...props}
          onSignOutEverywhere={onSignOutEverywhere}
          state={{ ...ON_STATE, accounts: [{ ...MARIA, capabilities }] }}
        />,
      );
      expect(within(rowFor(MARIA.username)).queryByRole("button")).toBeNull();
    }
  });

  it("offers only authorized removal while an account is pending", async () => {
    const pending = {
      ...MARIA,
      pending: true,
      capabilities: { ...ALLOWED, signOutEverywhere: true },
    };
    const { user, props, rerender } = renderPanel({
      onSignOutEverywhere: vi.fn(),
      state: { ...ON_STATE, accounts: [pending] },
    });
    const row = within(rowFor(MARIA.username));
    expect(row.getByText("Pending")).toBeInTheDocument();
    expect(row.getByRole("combobox")).toBeDisabled();
    expect(row.queryByRole("button", { name: /Manage access/ })).toBeNull();
    await user.click(actionsButton(MARIA.username));
    expect(
      screen.getAllByRole("menuitem").map((item) => item.textContent),
    ).toEqual(["Remove maria.k…"]);
    await user.keyboard("{Escape}");
    rerender(
      <UsersPanel
        {...props}
        state={{
          ...ON_STATE,
          accounts: [
            {
              ...pending,
              capabilities: { ...pending.capabilities, remove: false },
            },
          ],
        }}
      />,
    );
    expect(within(rowFor(MARIA.username)).queryByRole("button")).toBeNull();
  });

  it("renders people, roles, access, activity and invites from controlled data", () => {
    const { handlers } = renderPanel();

    expect(
      screen.getByRole("heading", { level: 1, name: "Users" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Invite people" }),
    ).toBeInTheDocument();
    const modeSwitch = screen.getByRole("switch", { name: "Multi-user mode" });
    expect(modeSwitch).toHaveAttribute("aria-checked", "true");
    expect(screen.getByText("On")).toBeInTheDocument();

    const people = screen.getByRole("region", { name: "People" });
    expect(within(people).getByRole("heading", { level: 2 })).toHaveTextContent(
      /^People\s*4$/,
    );
    const table = within(people).getByRole("table");
    expect(
      within(table)
        .getAllByRole("columnheader")
        .map((header) => header.textContent),
    ).toEqual(["Person", "Role", "Can open", "Last active", "Actions"]);
    expect(
      within(table)
        .getAllByRole("row")
        .slice(1)
        .map((row) => within(row).getByRole("combobox").textContent),
    ).toEqual(["Admin", "Admin", "User", "User"]);

    const owner = rowFor("svakhreev");
    expect(within(owner).getByText("Owner")).toBeInTheDocument();
    expect(within(owner).getByText("Everything")).toBeInTheDocument();
    expect(within(owner).getByText("just now")).toBeInTheDocument();

    const self = rowFor("olga");
    expect(within(self).getByText("You")).toBeInTheDocument();
    expect(within(table).getAllByText("You")).toHaveLength(1);
    expect(within(self).getByText("2h ago")).toBeInTheDocument();

    expect(
      within(rowFor("maria.k")).getByRole("button", {
        name: "Manage access for maria.k: 3 chats, 1 task",
      }),
    ).toBeInTheDocument();
    expect(within(rowFor("maria.k")).getByText("1d ago")).toBeInTheDocument();
    expect(
      within(rowFor("dmitry")).getByRole("button", {
        name: "Manage access for dmitry: Nothing yet",
      }),
    ).toBeInTheDocument();
    expect(within(rowFor("dmitry")).getByText("Unknown")).toBeInTheDocument();

    const invites = screen.getByRole("region", { name: "Invite links" });
    expect(
      within(invites).getByRole("heading", { level: 2 }),
    ).toHaveTextContent(/^Invite links\s*3$/);
    const expires = new Date(EXPIRES).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
    expect(expires).toContain("17");
    const inviteRows = within(invites).getAllByRole("listitem");
    expect(inviteRows).toHaveLength(3);
    [
      ["User invite", "inv_7q2m", `2 chats · Single use · Expires ${expires}`],
      ["Admin invite", "inv_9ftb", "Everything · 3 of 10 used · Never expires"],
      [
        "User invite",
        "inv_k3mx",
        "Access unknown · Uses unknown · Expiry unknown",
      ],
    ].forEach(([title, id, meta], index) => {
      const row = within(inviteRows[index]);
      expect(row.getByText(title)).toBeInTheDocument();
      expect(row.getByText(id)).toBeInTheDocument();
      expect(row.getByText(meta)).toBeInTheDocument();
      expect(row.getByRole("button")).toHaveAccessibleName(
        `Revoke ${title.toLowerCase()} ${id}`,
      );
    });
    expect(screen.queryByRole("button", { name: /copy/i })).toBeNull();
    expectNoCalls(handlers);
  });

  it("hands row and invite actions the stable id, never the display name", async () => {
    const { handlers, user } = renderPanel();

    await user.click(
      within(rowFor("maria.k")).getByRole("button", {
        name: "Manage access for maria.k: 3 chats, 1 task",
      }),
    );
    expect(handlers.onManageAccess).toHaveBeenCalledOnce();
    expect(handlers.onManageAccess).toHaveBeenCalledWith(MARIA.id);

    await user.click(actionsButton("dmitry"));
    await user.click(
      screen.getByRole("menuitem", { name: "Create password reset link…" }),
    );
    expect(handlers.onResetPassword).toHaveBeenCalledOnce();
    expect(handlers.onResetPassword).toHaveBeenCalledWith(DMITRY.id);

    await user.click(actionsButton("dmitry"));
    await user.click(screen.getByRole("menuitem", { name: "Remove dmitry…" }));
    expect(handlers.onRemove).not.toHaveBeenCalled();
    await user.click(
      within(removalDialog("dmitry")).getByRole("button", { name: "Remove" }),
    );
    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onRemove).toHaveBeenCalledWith(DMITRY.id);

    await user.click(
      screen.getByRole("button", { name: /^Revoke admin invite/ }),
    );
    expect(handlers.onRevokeInvite).toHaveBeenCalledOnce();
    expect(handlers.onRevokeInvite).toHaveBeenCalledWith("inv_9ftb");

    await user.click(screen.getByRole("button", { name: "Invite people" }));
    expect(handlers.onInvite).toHaveBeenCalledOnce();

    for (const handler of [
      handlers.onManageAccess,
      handlers.onResetPassword,
      handlers.onRemove,
    ]) {
      expect(handler).not.toHaveBeenCalledWith("maria.k");
      expect(handler).not.toHaveBeenCalledWith("dmitry");
    }
    expect(handlers.onChangeRole).not.toHaveBeenCalled();
    expect(handlers.onRequestDisable).not.toHaveBeenCalled();
  });

  it("tells otherwise identical invites apart by their management id", async () => {
    const terms: Omit<InviteSummary, "id"> = {
      role: "user",
      access: { kind: "selected", chats: 2, tasks: 0 },
      uses: { used: 0, limit: 1 },
      expiresAt: EXPIRES,
    };
    const { handlers, user } = renderPanel({
      state: {
        ...ON_STATE,
        invites: [
          { ...terms, id: "inv_a7k2" },
          { ...terms, id: "inv_p9w4" },
        ],
      },
    });

    const invites = screen.getByRole("region", { name: "Invite links" });
    const rows = within(invites).getAllByRole("listitem");
    expect(rows).toHaveLength(2);
    const [first, second] = rows;
    const expires = new Date(EXPIRES).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
    for (const row of [first, second]) {
      expect(within(row).getByText("User invite")).toBeInTheDocument();
      expect(
        within(row).getByText(`2 chats · Single use · Expires ${expires}`),
      ).toBeInTheDocument();
    }
    expect(within(first).getByText("inv_a7k2")).toBeInTheDocument();
    expect(within(first).queryByText("inv_p9w4")).toBeNull();
    expect(within(second).getByText("inv_p9w4")).toBeInTheDocument();
    expect(within(second).queryByText("inv_a7k2")).toBeNull();
    expect(within(first).getByRole("button")).toHaveAccessibleName(
      "Revoke user invite inv_a7k2",
    );
    expect(within(second).getByRole("button")).toHaveAccessibleName(
      "Revoke user invite inv_p9w4",
    );
    expect(within(invites).queryByRole("link")).toBeNull();
    expect(invites).not.toHaveTextContent(/https?:|#\//);

    within(second).getByRole("button").focus();
    await user.keyboard("{Enter}");
    expect(handlers.onRevokeInvite).toHaveBeenCalledOnce();
    expect(handlers.onRevokeInvite).toHaveBeenCalledWith("inv_p9w4");
  });

  it("requests a role change by id without flipping the role before the server answers", async () => {
    const { handlers, props, rerender, user } = renderPanel();

    await user.click(
      within(rowFor("maria.k")).getByRole("combobox", {
        name: "Role for maria.k",
      }),
    );
    await user.click(screen.getByRole("option", { name: "Admin" }));

    expect(handlers.onChangeRole).toHaveBeenCalledOnce();
    expect(handlers.onChangeRole).toHaveBeenCalledWith(MARIA.id, "admin");
    expect(
      within(rowFor("maria.k")).getByRole("combobox", {
        name: "Role for maria.k",
      }),
    ).toHaveTextContent("User");
    expect(
      within(rowFor("maria.k")).getByRole("button", {
        name: /^Manage access for maria\.k/,
      }),
    ).toBeInTheDocument();

    rerender(
      <UsersPanel
        {...props}
        state={{
          ...ON_STATE,
          accounts: [OWNER, OLGA, { ...MARIA, role: "admin" }, DMITRY],
        }}
      />,
    );

    const promoted = rowFor("maria.k");
    expect(
      within(promoted).getByRole("combobox", { name: "Role for maria.k" }),
    ).toHaveTextContent("Admin");
    expect(within(promoted).getByText("Everything")).toBeInTheDocument();
    expect(
      within(promoted).queryByRole("button", { name: /^Manage access/ }),
    ).toBeNull();
  });

  it("keeps the viewer's own role and removal locked while other rows stay actionable", async () => {
    const { handlers, user } = renderPanel();

    const ownRole = within(rowFor("olga")).getByRole("combobox", {
      name: "Role for olga",
    });
    expect(ownRole).toBeDisabled();
    expect(ownRole).not.toHaveAttribute("title");
    expect(
      within(roleCell("olga")).getByText("You can’t change your own role"),
    ).toBeInTheDocument();
    await user.click(ownRole);
    expect(screen.queryByRole("option")).toBeNull();

    await user.click(actionsButton("olga"));
    expect(
      screen.getAllByRole("menuitem").map((item) => item.textContent),
    ).toEqual(["Create password reset link…"]);
    await user.keyboard("{Escape}");

    expect(
      within(rowFor("dmitry")).getByRole("combobox", {
        name: "Role for dmitry",
      }),
    ).toBeEnabled();
    expect(roleCell("dmitry")).toHaveTextContent(/^User$/);
    await user.click(actionsButton("dmitry"));
    expect(
      screen.getAllByRole("menuitem").map((item) => item.textContent),
    ).toEqual(["Create password reset link…", "Remove dmitry…"]);
    await user.keyboard("{Escape}");

    expect(handlers.onChangeRole).not.toHaveBeenCalled();
    expect(handlers.onRemove).not.toHaveBeenCalled();
  });

  it("protects the owner account by its flag, not by its name", async () => {
    const impostor: AccountSummary = {
      ...DMITRY,
      id: "7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c",
      username: "owner",
    };
    const { handlers, user } = renderPanel({
      state: { ...ON_STATE, accounts: [OWNER, OLGA, impostor] },
    });

    const ownerRole = within(rowFor("svakhreev")).getByRole("combobox", {
      name: "Role for svakhreev",
    });
    expect(ownerRole).toBeDisabled();
    expect(ownerRole).not.toHaveAttribute("title");
    expect(
      within(roleCell("svakhreev")).getByText("The owner is always an admin"),
    ).toBeInTheDocument();
    await user.click(actionsButton("svakhreev"));
    expect(
      screen.getAllByRole("menuitem").map((item) => item.textContent),
    ).toEqual(["Create password reset link…"]);
    await user.click(
      screen.getByRole("menuitem", { name: "Create password reset link…" }),
    );
    expect(handlers.onResetPassword).toHaveBeenCalledWith(OWNER.id);

    expect(within(rowFor("owner")).queryByText("Owner")).toBeNull();
    expect(
      within(rowFor("owner")).getByRole("combobox", { name: "Role for owner" }),
    ).toBeEnabled();
    expect(roleCell("owner")).toHaveTextContent(/^User$/);
    await user.click(actionsButton("owner"));
    expect(
      screen.getByRole("menuitem", { name: "Remove owner…" }),
    ).toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(handlers.onRemove).not.toHaveBeenCalled();
  });

  it("offers only the actions the backend allows for each account", async () => {
    const locked: AccountSummary = { ...MARIA, capabilities: DENIED };
    const ownerWithoutReset: AccountSummary = {
      ...OWNER,
      capabilities: { ...ALLOWED, resetPassword: false },
    };
    const { handlers, user } = renderPanel({
      state: {
        ...ON_STATE,
        accounts: [ownerWithoutReset, OLGA, locked],
      },
    });

    const row = rowFor("maria.k");
    const role = within(row).getByRole("combobox", {
      name: "Role for maria.k",
    });
    expect(role).toBeDisabled();
    expect(role).not.toHaveAttribute("title");
    expect(
      within(roleCell("maria.k")).getByText(
        "Role changes aren’t available for this account",
      ),
    ).toBeInTheDocument();
    await user.click(role);
    expect(screen.queryByRole("option")).toBeNull();
    expect(within(row).getByText("3 chats, 1 task")).toBeInTheDocument();
    expect(within(row).queryByRole("button")).toBeNull();
    expect(
      within(rowFor("svakhreev")).queryByRole("button", {
        name: "More actions for svakhreev",
      }),
    ).toBeNull();
    expectNoCalls(handlers);
  });

  it("asks before removing and does nothing on Cancel or Escape", async () => {
    const { handlers, user } = renderPanel();

    const dialog = await openRemoval(user, "dmitry");
    expect(screen.queryByRole("button", { name: "Invite people" })).toBeNull();
    expect(dialog).toHaveAccessibleDescription(removalDescription("dmitry"));
    expect(
      within(dialog)
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual(["Cancel", "Remove"]);
    expect(
      within(dialog).getByRole("button", { name: "Cancel" }),
    ).toHaveFocus();
    expectNoCalls(handlers);

    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expectNoCalls(handlers);

    await openRemoval(user, "dmitry");
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(rowFor("dmitry")).toBeInTheDocument();
    expectNoCalls(handlers);
  });

  it("returns focus to the actions button that opened the removal after Cancel or Escape", async () => {
    const { handlers, user } = renderPanel();
    const trigger = actionsButton("dmitry");

    const dialog = await openRemoval(user, "dmitry");
    expect(
      within(dialog).getByRole("button", { name: "Cancel" }),
    ).toHaveFocus();
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(trigger).toHaveFocus();
    expect(screen.queryByRole("menu")).toBeNull();
    expectNoCalls(handlers);

    await user.keyboard("{Enter}");
    const remove = screen.getByRole("menuitem", { name: "Remove dmitry…" });
    const menuItems = screen.getAllByRole("menuitem");
    for (
      let i = 0;
      i < menuItems.length && document.activeElement !== remove;
      i++
    ) {
      await user.keyboard("{ArrowDown}");
    }
    expect(remove).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(
      within(removalDialog("dmitry")).getByRole("button", { name: "Cancel" }),
    ).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(trigger).toHaveFocus();
    expect(screen.queryByRole("menu")).toBeNull();
    expectNoCalls(handlers);

    const confirm = await openRemoval(user, "dmitry");
    await user.click(within(confirm).getByRole("button", { name: "Remove" }));
    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onRemove).toHaveBeenCalledWith(DMITRY.id);
  });

  it("returns focus to the exact trigger the removal came from", async () => {
    const { handlers, user } = renderPanel();
    const tableTrigger = actionsButton("dmitry");
    const otherTrigger = screen
      .getAllByRole("button", { name: "More actions for dmitry" })
      .find((button) => button !== tableTrigger);
    if (!otherTrigger) throw new Error("No second actions button for dmitry");

    await user.click(otherTrigger);
    await user.click(screen.getByRole("menuitem", { name: "Remove dmitry…" }));
    await user.keyboard("{Escape}");

    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(otherTrigger).toHaveFocus();
    expect(tableTrigger).not.toHaveFocus();
    expectNoCalls(handlers);
  });

  it.each<[string, AccountSummary[]]>([
    ["the account disappears", [OWNER, OLGA, MARIA]],
    [
      "another account takes over its name",
      [
        OWNER,
        OLGA,
        MARIA,
        { ...DMITRY, id: "5d7f9b1c3e5a7c9e1b3d5f7a9c1e3b5d" },
      ],
    ],
    [
      "the server withdraws removal but keeps other actions",
      [
        OWNER,
        OLGA,
        MARIA,
        { ...DMITRY, capabilities: { ...ALLOWED, remove: false } },
      ],
    ],
  ])(
    "moves focus to no account's actions when %s while confirming",
    async (_, accounts) => {
      const { handlers, props, rerender, user } = renderPanel();
      await openRemoval(user, "dmitry");

      rerender(<UsersPanel {...props} state={{ ...ON_STATE, accounts }} />);
      await act(async () => {
        await new Promise<void>((resolve) => {
          setTimeout(resolve, 0);
        });
      });

      expect(screen.queryByRole("alertdialog")).toBeNull();
      for (const button of screen.getAllByRole("button", {
        name: /^More actions for /,
      })) {
        expect(button).not.toHaveFocus();
      }
      expect(document.body).toHaveFocus();
      await user.keyboard("{Enter}");
      expect(screen.queryByRole("menu")).toBeNull();
      expectNoCalls(handlers);
    },
  );

  it("requests removal of exactly the displayed account once, after explicit confirmation", async () => {
    const { handlers, props, rerender, user } = renderPanel({
      viewer: OWNER_VIEWER,
    });

    const dialog = await openRemoval(user, "olga");
    expect(handlers.onRemove).not.toHaveBeenCalled();
    await user.click(within(dialog).getByRole("button", { name: "Remove" }));

    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onRemove).toHaveBeenCalledWith(OLGA.id);
    expect(handlers.onRemove).not.toHaveBeenCalledWith("olga");
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(rowFor("olga")).toBeInTheDocument();
    expect(screen.queryByText(/removed/i)).toBeNull();

    rerender(<UsersPanel {...props} />);
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onResetPassword).not.toHaveBeenCalled();
    expect(handlers.onChangeRole).not.toHaveBeenCalled();
    expect(handlers.onRevokeInvite).not.toHaveBeenCalled();
  });

  it.each<[string, Partial<UsersPanelProps>]>([
    [
      "the account disappears",
      { state: { ...ON_STATE, accounts: [OWNER, OLGA, MARIA] } },
    ],
    [
      "another account takes over its name",
      {
        state: {
          ...ON_STATE,
          accounts: [
            OWNER,
            OLGA,
            MARIA,
            { ...DMITRY, id: "5d7f9b1c3e5a7c9e1b3d5f7a9c1e3b5d" },
          ],
        },
      },
    ],
    [
      "the server withdraws removal",
      {
        state: {
          ...ON_STATE,
          accounts: [
            OWNER,
            OLGA,
            MARIA,
            { ...DMITRY, capabilities: { ...ALLOWED, remove: false } },
          ],
        },
      },
    ],
    [
      "the account becomes the owner",
      {
        state: {
          ...ON_STATE,
          accounts: [
            { ...OWNER, owner: false },
            OLGA,
            MARIA,
            { ...DMITRY, owner: true },
          ],
        },
      },
    ],
    [
      "the viewer becomes that account",
      { viewer: { kind: "account", accountId: DMITRY.id, role: "admin" } },
    ],
    [
      "the viewer is no longer an admin",
      { viewer: { ...ADMIN_VIEWER, role: "user" } },
    ],
    ["a different admin is viewing", { viewer: OWNER_VIEWER }],
    ["multi-user mode turns off", { state: { status: "off" } }],
    ["the list reloads", { state: { status: "loading" } }],
  ])(
    "closes the confirmation instead of retargeting it when %s",
    async (_, change) => {
      const { handlers, props, rerender, user } = renderPanel();
      await openRemoval(user, "dmitry");

      rerender(<UsersPanel {...props} {...change} />);
      expect(screen.queryByRole("alertdialog")).toBeNull();

      rerender(<UsersPanel {...props} />);
      expect(screen.queryByRole("alertdialog")).toBeNull();
      expect(rowFor("dmitry")).toBeInTheDocument();
      expectNoCalls(handlers);
    },
  );

  it("keeps the confirmation on the same account when unrelated rows change", async () => {
    const { handlers, props, rerender, user } = renderPanel();
    await openRemoval(user, "dmitry");

    rerender(
      <UsersPanel
        {...props}
        state={{ ...ON_STATE, accounts: [DMITRY, OWNER, OLGA] }}
      />,
    );
    const dialog = removalDialog("dmitry");
    await user.click(within(dialog).getByRole("button", { name: "Remove" }));
    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onRemove).toHaveBeenCalledWith(DMITRY.id);
  });

  it("shows markup-like display names as plain text and removes by id", async () => {
    const name = '<img src=x onerror="alert(1)"><b>eve</b>';
    const eve: AccountSummary = {
      ...DMITRY,
      id: "2b4d6f8a0c2e4b6d8f0a2c4e6b8d0f2a",
      username: name,
    };
    const { handlers, user } = renderPanel({
      state: { ...ON_STATE, accounts: [OWNER, OLGA, eve] },
    });

    const dialog = await openRemoval(user, name);
    expect(within(dialog).getByRole("heading")).toHaveTextContent(
      `Remove ${name}?`,
    );
    expect(dialog).toHaveAccessibleDescription(removalDescription(name));
    expect(dialog.querySelector("img, b")).toBeNull();

    await user.click(within(dialog).getByRole("button", { name: "Remove" }));
    expect(handlers.onRemove).toHaveBeenCalledOnce();
    expect(handlers.onRemove).toHaveBeenCalledWith(eve.id);
  });

  it("leaves reset, invite and revoke immediate around a removal confirmation", async () => {
    const { handlers, user } = renderPanel();

    const dialog = await openRemoval(user, "dmitry");
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));

    await user.click(actionsButton("maria.k"));
    await user.click(
      screen.getByRole("menuitem", { name: "Create password reset link…" }),
    );
    expect(handlers.onResetPassword).toHaveBeenCalledOnce();
    expect(handlers.onResetPassword).toHaveBeenCalledWith(MARIA.id);
    expect(screen.queryByRole("alertdialog")).toBeNull();

    await user.click(screen.getByRole("button", { name: "Invite people" }));
    expect(handlers.onInvite).toHaveBeenCalledOnce();
    await user.click(
      screen.getByRole("button", { name: /^Revoke admin invite/ }),
    );
    expect(handlers.onRevokeInvite).toHaveBeenCalledOnce();
    expect(handlers.onRevokeInvite).toHaveBeenCalledWith("inv_9ftb");
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(handlers.onRemove).not.toHaveBeenCalled();
  });

  it("lets both the owner and an admin request disabling without switching optimistically", async () => {
    for (const viewer of [OWNER_VIEWER, ADMIN_VIEWER]) {
      const { handlers, unmount, user } = renderPanel({ viewer });
      const modeSwitch = screen.getByRole("switch", {
        name: "Multi-user mode",
      });
      await user.click(modeSwitch);
      expect(handlers.onRequestDisable).toHaveBeenCalledOnce();
      expect(handlers.onRequestEnable).not.toHaveBeenCalled();
      expect(modeSwitch).toHaveAttribute("aria-checked", "true");
      unmount();
    }
  });

  it("shows a refused mode request and keeps the server's mode", () => {
    renderPanel({
      modeRequest: {
        status: "failed",
        message:
          "The daemon listens on the network and no other credential protects it.",
      },
    });

    expect(screen.getByRole("alert")).toHaveTextContent(
      "The daemon listens on the network and no other credential protects it.",
    );
    const modeSwitch = screen.getByRole("switch", { name: "Multi-user mode" });
    expect(modeSwitch).toHaveAttribute("aria-checked", "true");
    expect(modeSwitch).toBeEnabled();
  });

  it("blocks repeated mode requests while one is pending", async () => {
    const { handlers, user } = renderPanel({
      viewer: OWNER_VIEWER,
      modeRequest: { status: "pending" },
    });

    const modeSwitch = screen.getByRole("switch", { name: "Multi-user mode" });
    expect(modeSwitch).toBeDisabled();
    await user.click(modeSwitch);
    expect(handlers.onRequestDisable).not.toHaveBeenCalled();
  });

  it("renders the true off state with an enable request for the owner only", async () => {
    const owner = renderPanel({
      viewer: OWNER_VIEWER,
      state: { status: "off" },
    });

    expect(
      screen.getByText(
        "Let teammates use this Refact from their own browsers.",
      ),
    ).toBeInTheDocument();
    expect(screen.getByText("Off")).toBeInTheDocument();
    expect(
      screen.getAllByRole("listitem").map((item) => item.textContent),
    ).toEqual([
      "Everyone signs in with a username and password. Browsers can save and autofill them, and sessions don’t expire.",
      "You become the first admin. Admins invite people and choose which chats and tasks each person can open.",
      "Chats can be shared. Messages show who wrote them, and the model sees the author’s name.",
    ]);
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByRole("button", { name: "Invite people" })).toBeNull();
    expectNoCalls(owner.handlers);

    const modeSwitch = screen.getByRole("switch", { name: "Multi-user mode" });
    expect(modeSwitch).toHaveAttribute("aria-checked", "false");
    await owner.user.click(modeSwitch);
    await owner.user.click(
      screen.getByRole("button", { name: "Turn on multi-user mode…" }),
    );
    expect(owner.handlers.onRequestEnable).toHaveBeenCalledTimes(2);
    expect(owner.handlers.onRequestDisable).not.toHaveBeenCalled();
    expect(modeSwitch).toHaveAttribute("aria-checked", "false");
    owner.unmount();

    const admin = renderPanel({ state: { status: "off" } });
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.queryAllByRole("button")).toHaveLength(0);
    expect(
      screen.getByText("Only the owner can turn on multi-user mode."),
    ).toBeInTheDocument();
    expectNoCalls(admin.handlers);
  });

  it("disables the owner's enable request while it is pending", async () => {
    const { handlers, user } = renderPanel({
      viewer: OWNER_VIEWER,
      state: { status: "off" },
      modeRequest: { status: "pending" },
    });

    const enable = screen.getByRole("button", {
      name: "Turn on multi-user mode…",
    });
    expect(enable).toBeDisabled();
    await user.click(enable);
    expect(handlers.onRequestEnable).not.toHaveBeenCalled();
  });

  it.each<[string, UsersViewer, UsersPanelState]>([
    ["a signed-in user", USER_VIEWER, ON_STATE],
    ["an unauthenticated visitor", { kind: "unauthenticated" }, ON_STATE],
    [
      "a signed-in user while loading fails",
      USER_VIEWER,
      {
        status: "error",
        message: "accounts.json: owner 6b1f0c9a is not an admin",
      },
    ],
    ["a signed-in user while the mode is off", USER_VIEWER, { status: "off" }],
  ])("shows %s nothing but an unauthorized notice", (_, viewer, state) => {
    const { container, handlers } = renderPanel({ viewer, state });

    expect(
      screen.getByRole("heading", { name: "Only admins can manage users" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryAllByRole("button")).toHaveLength(0);
    const exposed = [
      container.textContent ?? "",
      ...Array.from(container.querySelectorAll("[aria-label],[title]")).map(
        (element) =>
          `${element.getAttribute("aria-label") ?? ""} ${
            element.getAttribute("title") ?? ""
          }`,
      ),
    ].join("\n");
    for (const secret of [
      ...ACCOUNTS.map((account) => account.username),
      ...ACCOUNTS.map((account) => account.id),
      ...INVITES.map((invite) => invite.id),
      "Invite links",
      "6b1f0c9a",
    ]) {
      expect(exposed).not.toContain(secret);
    }
    expectNoCalls(handlers);
  });

  it("keeps loading, error and empty states distinct", async () => {
    const loading = renderPanel({ state: { status: "loading" } });
    expect(
      screen.getByRole("status", { name: "Loading users" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByText("No accounts yet")).toBeNull();
    expectNoCalls(loading.handlers);
    loading.unmount();

    const failed = renderPanel({
      state: { status: "error", message: "Account store is unreadable." },
    });
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent("Couldn’t load users");
    expect(alert).toHaveTextContent("Account store is unreadable.");
    expect(screen.queryByRole("status")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    await failed.user.click(screen.getByRole("button", { name: "Try again" }));
    expect(failed.handlers.onRetry).toHaveBeenCalledOnce();
    failed.unmount();

    const empty = renderPanel({
      state: { status: "on", accounts: [], invites: [] },
    });
    expect(
      screen.getByRole("heading", { name: "No accounts yet" }),
    ).toBeInTheDocument();
    expect(screen.getByText("No active invite links.")).toBeInTheDocument();
    expect(
      within(screen.getByRole("region", { name: "People" })).getByRole(
        "heading",
        { level: 2 },
      ),
    ).toHaveTextContent(/^People\s*0$/);
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByRole("status")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(
      screen.getByRole("button", { name: "Invite people" }),
    ).toBeInTheDocument();
    expectNoCalls(empty.handlers);
  });

  it("says invite links are unavailable instead of claiming there are none", () => {
    renderPanel({ state: { ...ON_STATE, invites: null } });

    const invites = screen.getByRole("region", { name: "Invite links" });
    expect(
      within(invites).getByText("Invite links aren’t available right now."),
    ).toBeInTheDocument();
    expect(within(invites).queryByText("No active invite links.")).toBeNull();
    expect(
      within(invites).getByRole("heading", { level: 2 }),
    ).toHaveTextContent(/^Invite links$/);
    expect(within(invites).queryByRole("button")).toBeNull();
  });
});
