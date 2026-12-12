import { afterEach, describe, expect, it, vi } from "vitest";

import { provideSessionPermissions } from "../../features/Auth/AuthGate/authPermissions";
import type { Config } from "../../features/Config/configSlice";
import type { WhoamiSession } from "../../services/refact/authApi";
import { render, screen, waitFor, within } from "../../utils/test-utils";
import { Dropdown } from "./Dropdown";

const initialHref = window.location.href;
const admin = { id: "acct_42", username: "owner", role: "admin" } as const;
const adminSession: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: admin },
};

async function openMenu(
  session?: WhoamiSession,
  host: Config["host"] = "web",
  first = "Settings",
) {
  const dropdown = <Dropdown handleNavigation={vi.fn()} />;
  const { user } = render(
    session ? provideSessionPermissions(session, dropdown) : dropdown,
    {
      preloadedState: {
        config: { host, lspPort: 8001, themeProps: { appearance: "dark" } },
      },
    },
  );
  screen.getByRole("button", { name: "Menu" }).focus();
  await user.keyboard("{ArrowDown}");
  const menu = await screen.findByRole("menu");
  const items = within(menu);
  expect(items.getByRole("menuitem", { name: first })).toHaveFocus();
  expect(items.queryByRole("menuitem", { name: "Users" })).toBeNull();
  return { user, items, menu };
}

afterEach(() => {
  window.history.replaceState(null, "", initialHref);
});

describe("Dropdown account menu", () => {
  it.each([
    {
      path: "/",
      endpoint: "/v1/auth/logout",
      account: {
        id: "member",
        username: "Ada <em>Lovelace</em>",
        role: "user",
      },
      label: "User",
      activation: "click",
    },
    {
      path: "/p/demo/?role=owner#/settings",
      endpoint: "/p/demo/v1/auth/logout",
      account: admin,
      label: "Admin",
      activation: "keyboard",
    },
  ] as const)(
    "shows the verified $label and submits a native POST from $path by $activation",
    async ({ path, endpoint, account, label, activation }) => {
      window.history.replaceState(null, "", path);
      const { user, items } = await openMenu(
        {
          mode: "on",
          caller: { kind: "account", account },
        },
        "web",
        label === "User" ? "Knowledge" : "Settings",
      );
      expect(items.getByText(account.username)).toBeVisible();
      expect(items.getByText(label)).toBeVisible();
      expect(items.queryByText(/Host owner/)).toBeNull();
      const signOut = items.getByRole<HTMLButtonElement>("menuitem", {
        name: "Sign out",
      });
      expect(signOut).toHaveAttribute("type", "submit");
      const form = signOut.form;
      expect(form).toHaveAttribute("action", "v1/auth/logout");
      expect(form?.action).toBe(`${window.location.origin}${endpoint}`);
      expect(form?.method).toBe("post");

      const submit = vi.fn((event: SubmitEvent) => {
        const { defaultPrevented, submitter, target } = event;
        event.preventDefault();
        return { defaultPrevented, submitter, target };
      });
      document.addEventListener("submit", submit);
      try {
        if (activation === "keyboard") {
          await user.keyboard("{End}");
          await waitFor(() => expect(signOut).toHaveFocus());
          await user.keyboard("{Enter}");
        } else {
          await user.click(signOut);
        }
      } finally {
        document.removeEventListener("submit", submit);
      }
      expect(submit).toHaveBeenCalledTimes(1);
      expect(submit).toHaveReturnedWith({
        defaultPrevented: false,
        submitter: signOut,
        target: form,
      });
    },
  );

  it("keeps only read paths, appearance and sign-out for a member named owner", async () => {
    const { items } = await openMenu(
      {
        mode: "on",
        caller: { kind: "account", account: { ...admin, role: "user" } },
      },
      "web",
      "Knowledge",
    );
    expect(
      items.getAllByRole("menuitem").map((item) => item.textContent?.trim()),
    ).toEqual([
      "Knowledge",
      "Code Intelligence",
      "Toggle Dark Mode",
      "Sign out",
    ]);
  });

  it("retains project tools for admins without inventing Users context", async () => {
    const { items } = await openMenu(adminSession);
    for (const name of [
      "Manage Knowledge",
      "Code Intelligence",
      "Report a bug",
      "Usage Dashboard",
      "Performance",
    ]) {
      expect(items.getByRole("menuitem", { name })).toBeVisible();
    }
  });

  it("identifies the host owner without offering sign-out", async () => {
    const { items, menu } = await openMenu({
      mode: "on",
      caller: { kind: "owner", account: { ...admin, username: "Grace" } },
    });
    expect(items.getByText("Grace")).toBeVisible();
    expect(items.getByText("Admin · Host owner")).toBeVisible();
    expect(items.queryByText("Sign out")).toBeNull();
    expect(menu.querySelector("form")).toBeNull();
  });

  it.each([
    { name: "no provider", session: undefined },
    {
      name: "mode off",
      session: { mode: "off", caller: { kind: "owner", account: null } },
    },
    {
      name: "signed out",
      session: { mode: "on", caller: { kind: "unauthenticated" } },
    },
  ] as const)(
    "keeps appearance but omits account actions with $name",
    async ({ session }) => {
      const signedOut = session?.mode === "on";
      const { items, menu } = await openMenu(
        session,
        "web",
        signedOut ? "Toggle Dark Mode" : "Settings",
      );
      if (signedOut) expect(items.getAllByRole("menuitem")).toHaveLength(1);
      expect(
        items.getByRole("menuitem", { name: "Toggle Dark Mode" }),
      ).toBeVisible();
      expect(items.queryByText(/^(Admin|User)|Host owner|Sign out/)).toBeNull();
      expect(menu.querySelector("form")).toBeNull();
    },
  );

  it.each(["ide", "vscode", "jetbrains"] as const)(
    "keeps the verified browser account out of the %s menu",
    async (host) => {
      const { items, menu } = await openMenu(adminSession, host);
      expect(
        items.getByRole("menuitem", { name: "Edit privacy.yaml" }),
      ).toBeVisible();
      expect(items.queryByText(admin.username)).toBeNull();
      expect(items.queryByText(/Admin|Sign out/)).toBeNull();
      expect(menu.querySelector("form")).toBeNull();
    },
  );
});
