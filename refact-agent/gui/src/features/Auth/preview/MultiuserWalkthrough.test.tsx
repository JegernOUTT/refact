import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { MultiuserWalkthrough } from "./MultiuserWalkthrough";

const USERNAME = "river.sample";
const PASSWORD = "walkthrough-secret-42";
const NEW_PASSWORD = "another-secret-77";
const DISCLAIMER =
  "Preview only. Sample data stays in this page: no real sign-in, account, access grant, network request or revocation happens.";
const FORM_STOPPED =
  "Preview only: the form was stopped before sending. No account was created, no one was signed in and no password was changed.";
const NOT_PUBLIC =
  "People can post in chats they can open. This does not create a public link.";
const AUDIENCE = "Anyone with the link, no sign-in";
const NOT_MEMBER =
  "Not a member invite: whoever has the link can open it, and you can't limit it to named people.";
const COPY_OFF = "Copying is off here, so nothing goes to your clipboard.";

const initialHref = window.location.href;
let submits: boolean[] = [];

function recordSubmit(event: Event) {
  submits.push(event.defaultPrevented);
  event.preventDefault();
}

function storedText(): string {
  const entries: string[] = [];
  for (const storage of [window.localStorage, window.sessionStorage]) {
    for (let index = 0; index < storage.length; index += 1) {
      const key = storage.key(index);
      if (key !== null) entries.push(key, storage.getItem(key) ?? "");
    }
  }
  return entries.join("\n");
}

function walkthroughNav() {
  return screen.getByRole("navigation", { name: "Multi-user walkthrough" });
}

function step(name: string) {
  return within(walkthroughNav()).getByRole("button", { name });
}

function result() {
  return screen.getByRole("status", { name: "Preview result" });
}

function form(name: string): HTMLFormElement {
  const element = screen.getByRole("form", { name });
  if (!(element instanceof HTMLFormElement)) {
    throw new Error(`${name} is not a native form`);
  }
  return element;
}

function preventedAtForm(target: HTMLFormElement): boolean[] {
  const seen: boolean[] = [];
  target.addEventListener("submit", (event) => {
    seen.push(event.defaultPrevented);
  });
  return seen;
}

function manageAccess(name: string) {
  return within(screen.getByRole("table")).getByRole("button", {
    name: new RegExp(`^Manage access for ${name.replace(".", "\\.")}: `),
  });
}

function expectOnlyTicked(sheet: HTMLElement, names: readonly string[]) {
  const ticked = within(sheet).queryAllByRole("checkbox", { checked: true });
  expect(ticked).toHaveLength(names.length);
  for (const name of names) {
    expect(ticked).toContain(within(sheet).getByRole("checkbox", { name }));
  }
}

function shareDialog() {
  return screen.getByRole("dialog", { name: "Public link" });
}

function linkField() {
  return within(shareDialog()).getByRole("textbox", { name: "Public link" });
}

function expectSampleLink(kind: string, index: number) {
  const field = linkField();
  expect(field).toHaveAttribute("readonly");
  expect(field).toHaveValue(
    `https://share.preview.invalid/${kind}/sample-${index}`,
  );
  const value = field instanceof HTMLInputElement ? field.value : "";
  expect(new URL(value).hostname.endsWith(".invalid")).toBe(true);
  expect(within(shareDialog()).queryAllByRole("link")).toHaveLength(0);
  expect(document.querySelector('a[href*=".invalid"]')).toBeNull();
}

beforeEach(() => {
  submits = [];
  document.addEventListener("submit", recordSubmit);
});

afterEach(() => {
  document.removeEventListener("submit", recordSubmit);
  window.history.replaceState(null, "", initialHref);
  vi.restoreAllMocks();
});

describe("MultiuserWalkthrough", () => {
  it("opens every screen from the navigator under its own route heading", async () => {
    const { user } = render(<MultiuserWalkthrough />);

    expect(
      within(walkthroughNav())
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual([
      "Join with an invite",
      "Reset a password",
      "Users and access",
      "Public link",
    ]);
    expect(step("Join with an invite")).toHaveAttribute("aria-current", "page");
    expect(
      screen.getByRole("heading", { level: 1, name: "Join Refact" }),
    ).toBeInTheDocument();

    for (const [name, heading] of [
      ["Reset a password", "Choose a new password"],
      ["Users and access", "Users"],
      ["Public link", "Share one item"],
      ["Join with an invite", "Join Refact"],
    ]) {
      await user.click(step(name));
      const headings = screen.getAllByRole("heading", { level: 1 });
      expect(headings).toHaveLength(1);
      expect(headings[0]).toHaveAccessibleName(heading);
      const current = within(walkthroughNav())
        .getAllByRole("button")
        .filter((button) => button.getAttribute("aria-current") === "page");
      expect(current).toHaveLength(1);
      expect(current[0]).toBe(step(name));
    }
  });

  it("says on every screen that nothing real happens", async () => {
    const { user } = render(<MultiuserWalkthrough />);

    for (const name of [
      "Join with an invite",
      "Reset a password",
      "Users and access",
      "Public link",
    ]) {
      await user.click(step(name));
      expect(
        screen.getByText(/^Sample data stays in this page/),
      ).toHaveTextContent(DISCLAIMER);
      expect(result()).toBeEmptyDOMElement();
    }
  });

  it("opens the join form only for the invite facts of the fixture link", () => {
    render(<MultiuserWalkthrough />);

    const join = form("Join Refact");
    expect(join).toHaveAttribute("method", "post");
    expect(join).toHaveAttribute("action", "v1/auth/invite/preview-invite");
    expect(screen.queryByText("Checking your invite link…")).toBeNull();
    expect(screen.getByText(/invited you as a/)).toHaveTextContent(
      "avery.demo invited you as a User.",
    );
    expect(
      screen.getByText(/^This link works once and expires in 6 days\./),
    ).toBeInTheDocument();
  });

  it("stops a normal join submit in the capture phase without sending or keeping credentials", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user } = render(<MultiuserWalkthrough />);
    const atForm = preventedAtForm(form("Join Refact"));
    const href = window.location.href;

    await user.type(screen.getByLabelText("Username"), USERNAME);
    await user.type(screen.getByLabelText("Password"), PASSWORD);
    await user.click(
      screen.getByRole("button", { name: "Create account and sign in" }),
    );

    expect(atForm).toEqual([true]);
    expect(submits).toEqual([true]);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(window.location.href).toBe(href);
    expect(result()).toHaveTextContent(FORM_STOPPED);
    expect(result().textContent).not.toContain(USERNAME);
    expect(document.body.textContent).not.toContain(PASSWORD);
    expect(storedText()).not.toContain(PASSWORD);
    expect(storedText()).not.toContain(USERNAME);

    await user.click(step("Reset a password"));
    expect(result()).toBeEmptyDOMElement();
  });

  it("stops a normal reset submit without sending or keeping the new password", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Reset a password"));
    const reset = form("Choose a new password");
    const atForm = preventedAtForm(reset);

    expect(reset).toHaveAttribute("action", "v1/auth/reset/preview-reset");
    expect(screen.getByText(/^for/)).toHaveTextContent("for casey.demo");
    await user.type(screen.getByLabelText("New password"), NEW_PASSWORD);
    await user.click(screen.getByRole("button", { name: "Save new password" }));

    expect(atForm).toEqual([true]);
    expect(submits).toEqual([true]);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(result()).toHaveTextContent(FORM_STOPPED);
    expect(document.body.textContent).not.toContain(NEW_PASSWORD);
    expect(storedText()).not.toContain(NEW_PASSWORD);

    await user.click(screen.getByRole("radio", { name: "Broken link" }));
    expect(result()).toBeEmptyDOMElement();
  });

  it("offers nothing to submit for a broken invite or reset link", async () => {
    const { user } = render(<MultiuserWalkthrough />);

    await user.click(screen.getByRole("radio", { name: "Broken link" }));
    expect(
      screen.getByRole("heading", {
        level: 1,
        name: "This invite link is not valid",
      }),
    ).toBeInTheDocument();
    expect(document.querySelector("form")).toBeNull();
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(document.querySelector('input[type="password"]')).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Create account and sign in" }),
    ).toBeNull();

    await user.click(step("Reset a password"));
    expect(screen.getByRole("radio", { name: "Broken link" })).toBeChecked();
    expect(
      screen.getByRole("heading", { level: 1, name: "Reset link unavailable" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "This link is incomplete, expired or already used.",
    );
    expect(document.querySelector("form")).toBeNull();
    expect(document.querySelector('input[type="password"]')).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Save new password" }),
    ).toBeNull();
    expect(submits).toEqual([]);

    await user.click(screen.getByRole("radio", { name: "Valid link" }));
    expect(form("Choose a new password")).toBeInTheDocument();
  });

  it("opens the access sheet for the chosen account in the chosen project", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Users and access"));
    await user.click(screen.getByRole("radio", { name: "Beacon" }));

    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: Nothing yet",
    );
    expect(manageAccess("devon.demo")).toHaveAccessibleName(
      "Manage access for devon.demo: 2 chats, 1 task",
    );
    await user.click(manageAccess("casey.demo"));

    const sheet = screen.getByRole("dialog", { name: "casey.demo" });
    expect(within(sheet).getAllByRole("checkbox")).toHaveLength(3);
    for (const name of [
      "Chat: Incident review crane-23",
      "Task: Alert cleanup badger-15",
      "Chat: Roadmap notes wren-60",
    ]) {
      expect(within(sheet).getByRole("checkbox", { name })).not.toBeChecked();
    }
    expect(
      within(sheet).queryByRole("checkbox", { name: /Release notes draft/ }),
    ).toBeNull();
    await user.click(
      within(sheet).getByRole("checkbox", {
        name: "Chat: Incident review crane-23",
      }),
    );
    await user.click(
      within(sheet).getByRole("checkbox", {
        name: "Task: Alert cleanup badger-15",
      }),
    );
    await user.click(
      within(sheet).getByRole("button", { name: "Save access" }),
    );

    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(result()).toHaveTextContent(
      "Preview only: casey.demo’s access in Beacon is kept in this page until you change the sample project or viewer. No grant was sent.",
    );
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat, 1 task",
    );
    expect(manageAccess("devon.demo")).toHaveAccessibleName(
      "Manage access for devon.demo: 2 chats, 1 task",
    );

    await user.click(manageAccess("casey.demo"));
    const reopened = screen.getByRole("dialog", { name: "casey.demo" });
    expect(
      within(reopened).getByRole("checkbox", {
        name: "Chat: Incident review crane-23",
      }),
    ).toBeChecked();
    expect(
      within(reopened).getByRole("checkbox", {
        name: "Task: Alert cleanup badger-15",
      }),
    ).toBeChecked();
    expect(
      within(reopened).getByRole("checkbox", {
        name: "Chat: Roadmap notes wren-60",
      }),
    ).not.toBeChecked();
    await user.click(within(reopened).getByRole("button", { name: "Cancel" }));
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    await user.click(manageAccess("devon.demo"));
    const devon = screen.getByRole("dialog", { name: "devon.demo" });
    for (const name of [
      "Chat: Incident review crane-23",
      "Task: Alert cleanup badger-15",
      "Chat: Roadmap notes wren-60",
    ]) {
      expect(within(devon).getByRole("checkbox", { name })).toBeChecked();
    }
    await user.click(
      within(devon).getByRole("checkbox", {
        name: "Task: Alert cleanup badger-15",
      }),
    );
    await user.click(
      within(devon).getByRole("button", { name: "Save access" }),
    );

    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(result()).toHaveTextContent(
      "Preview only: devon.demo’s access in Beacon is kept in this page until you change the sample project or viewer. No grant was sent.",
    );
    expect(manageAccess("devon.demo")).toHaveAccessibleName(
      "Manage access for devon.demo: 2 chats",
    );
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat, 1 task",
    );
  });

  it("resets sample access when the project or viewer changes", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Users and access"));

    const grantEverything = async () => {
      await user.click(manageAccess("casey.demo"));
      const sheet = screen.getByRole("dialog", { name: "casey.demo" });
      await user.click(
        within(sheet).getByRole("radio", { name: "Everything" }),
      );
      await user.click(
        within(sheet).getByRole("button", { name: "Save access" }),
      );
      await waitFor(() => {
        expect(manageAccess("casey.demo")).toHaveAccessibleName(
          "Manage access for casey.demo: Everything",
        );
      });
    };

    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat",
    );
    await grantEverything();
    await user.click(screen.getByRole("radio", { name: "Admin" }));
    expect(result()).toBeEmptyDOMElement();
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat",
    );

    await grantEverything();
    await user.click(screen.getByRole("radio", { name: "Beacon" }));
    expect(result()).toBeEmptyDOMElement();
    await user.click(screen.getByRole("radio", { name: "Atlas" }));
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat",
    );
  });

  it("keeps saved sample access across screens until the sample project or viewer changes", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Users and access"));
    const openSheet = async (name: string) => {
      await user.click(manageAccess(name));
      return screen.getByRole("dialog", { name });
    };
    const closeSheet = async (sheet: HTMLElement) => {
      await user.click(within(sheet).getByRole("button", { name: "Cancel" }));
      await waitFor(() => {
        expect(screen.queryByRole("dialog")).toBeNull();
      });
    };

    const changed = await openSheet("casey.demo");
    await user.click(
      within(changed).getByRole("checkbox", {
        name: "Chat: Release notes draft otter-41",
      }),
    );
    await user.click(
      within(changed).getByRole("checkbox", {
        name: "Task: Launch plan lynx-07",
      }),
    );
    await user.click(
      within(changed).getByRole("button", { name: "Save access" }),
    );
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(result()).toHaveTextContent(
      "Preview only: casey.demo’s access in Atlas is kept in this page until you change the sample project or viewer. No grant was sent.",
    );
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 task",
    );

    await user.click(step("Public link"));
    expect(
      screen.getByRole("heading", { level: 1, name: "Share one item" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
    await user.click(step("Users and access"));

    expect(screen.queryByRole("dialog")).toBeNull();
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 task",
    );
    expect(manageAccess("devon.demo")).toHaveAccessibleName(
      "Manage access for devon.demo: Everything",
    );
    const kept = await openSheet("casey.demo");
    expect(
      within(kept).getByRole("radio", { name: "Selected chats and tasks" }),
    ).toBeChecked();
    expect(within(kept).getAllByRole("checkbox")).toHaveLength(4);
    expectOnlyTicked(kept, [
      "Task: Launch plan lynx-07",
      "Chat: Onboarding copy heron-12 started by casey.demo",
    ]);
    expect(within(kept).getByText("1 selected")).toBeInTheDocument();
    await closeSheet(kept);

    await user.click(screen.getByRole("radio", { name: "Admin" }));
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat",
    );
    const otherViewer = await openSheet("casey.demo");
    expectOnlyTicked(otherViewer, [
      "Chat: Release notes draft otter-41",
      "Chat: Onboarding copy heron-12 started by casey.demo",
    ]);
    expect(within(otherViewer).getByText("1 selected")).toBeInTheDocument();
    await closeSheet(otherViewer);

    await user.click(step("Public link"));
    await user.click(screen.getByRole("radio", { name: "Beacon" }));
    await user.click(step("Users and access"));
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: Nothing yet",
    );
    expect(manageAccess("devon.demo")).toHaveAccessibleName(
      "Manage access for devon.demo: 2 chats, 1 task",
    );
    const otherProject = await openSheet("casey.demo");
    expect(within(otherProject).getAllByRole("checkbox")).toHaveLength(3);
    expectOnlyTicked(otherProject, []);
    expect(within(otherProject).getByText("0 selected")).toBeInTheDocument();
    await closeSheet(otherProject);

    await user.click(screen.getByRole("radio", { name: "Atlas" }));
    await user.click(screen.getByRole("radio", { name: "Owner" }));
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 1 chat",
    );
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(storedText()).not.toContain("atlas-launch-plan");
  });

  it("does not carry form values or a sample link into the next visit of a screen", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.type(screen.getByLabelText("Username"), USERNAME);
    await user.type(screen.getByLabelText("Password"), PASSWORD);

    await user.click(step("Users and access"));
    expect(document.querySelector('input[type="password"]')).toBeNull();
    await user.click(step("Join with an invite"));
    expect(screen.getByLabelText("Username")).toHaveValue("");
    expect(screen.getByLabelText("Password")).toHaveValue("");

    await user.click(step("Public link"));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Create link" }),
    );
    expectSampleLink("chat", 1);
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Done" }),
    );
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    await user.click(step("Users and access"));
    await user.click(step("Public link"));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    expect(
      within(shareDialog()).queryByRole("textbox", { name: "Public link" }),
    ).toBeNull();
    expect(
      within(shareDialog()).getByRole("button", { name: "Create link" }),
    ).toBeEnabled();
  });

  it("keeps member access to chats and tasks apart from public links", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Users and access"));
    await user.click(manageAccess("casey.demo"));

    const sheet = screen.getByRole("dialog", { name: "casey.demo" });
    expect(within(sheet).getByText(NOT_PUBLIC)).toBeInTheDocument();
    expect(sheet).not.toHaveTextContent(AUDIENCE);
    expect(within(sheet).queryByRole("textbox")).toBeNull();
    expect(
      within(sheet).queryByRole("button", { name: "Create link" }),
    ).toBeNull();
    await user.click(
      within(sheet).getByRole("checkbox", { name: "Chat: Scratchpad fox-88" }),
    );
    await user.click(
      within(sheet).getByRole("button", { name: "Save access" }),
    );
    await waitFor(() => {
      expect(result()).toHaveTextContent("No grant was sent.");
    });
    expect(result()).not.toHaveTextContent(/link/i);
    expect(manageAccess("casey.demo")).toHaveAccessibleName(
      "Manage access for casey.demo: 2 chats",
    );

    await user.click(step("Public link"));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    const dialog = shareDialog();
    expect(within(dialog).getByText(AUDIENCE)).toBeInTheDocument();
    expect(within(dialog).getByText(NOT_MEMBER)).toBeInTheDocument();
    expect(dialog).not.toHaveTextContent(NOT_PUBLIC);
    expect(within(dialog).queryByRole("checkbox")).toBeNull();
    expect(within(dialog).queryByRole("searchbox")).toBeNull();
    expect(
      within(dialog).queryByRole("button", { name: "Save access" }),
    ).toBeNull();
  });

  it.each([
    {
      item: "Message",
      kind: "message",
      title: "A reply in Release notes draft",
      live: "Live: later edits to this message become visible to anyone with the link.",
      confirm: "I understand later edits to this message will be visible",
      noun: "message",
    },
    {
      item: "Chat",
      kind: "chat",
      title: "Release notes draft",
      live: "Live: later edits and new replies become visible to anyone with the link.",
      confirm: "I understand later edits and new replies will be visible",
      noun: "chat",
    },
  ])(
    "shares exactly one $kind as a snapshot or a live sample link",
    async ({ item, kind, title, live, confirm, noun }) => {
      const { user } = render(<MultiuserWalkthrough />);
      await user.click(step("Public link"));
      await user.click(screen.getByRole("radio", { name: item }));
      expect(screen.getByText(title)).toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Share publicly…" }));

      const dialog = shareDialog();
      expect(
        within(dialog).getByRole("radio", { name: "Snapshot" }),
      ).toBeChecked();
      await user.click(
        within(dialog).getByRole("button", { name: "Create link" }),
      );
      expectSampleLink(kind, 1);

      await user.click(
        within(dialog).getByRole("button", { name: "Revoke link" }),
      );
      await user.click(within(dialog).getByRole("radio", { name: "Live" }));
      expect(within(dialog).getByText(live)).toBeInTheDocument();
      expect(
        within(dialog).getByRole("button", { name: "Create link" }),
      ).toBeDisabled();
      await user.click(within(dialog).getByRole("checkbox", { name: confirm }));
      await user.click(
        within(dialog).getByRole("button", { name: "Create link" }),
      );
      expectSampleLink(kind, 2);
      expect(within(dialog).getByText(live)).toBeInTheDocument();

      await user.click(within(dialog).getByRole("button", { name: "Done" }));
      await waitFor(() => {
        expect(screen.queryByRole("dialog")).toBeNull();
      });
      expect(result()).toHaveTextContent(
        `Preview only: made a live sample link for one ${noun}. Its .invalid address opens nothing.`,
      );
    },
  );

  it("shares a published App read-only without write controls", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Public link"));
    await user.click(screen.getByRole("radio", { name: "Published App" }));
    expect(screen.getByText("Launch status board")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));

    const dialog = shareDialog();
    expect(
      within(dialog).getByText(
        "A read-only link to the published App. App actions and saving are off for recipients.",
      ),
    ).toBeInTheDocument();
    for (const role of [
      "radiogroup",
      "radio",
      "checkbox",
      "combobox",
      "switch",
    ] as const) {
      expect(within(dialog).queryAllByRole(role)).toHaveLength(0);
    }
    await user.click(
      within(dialog).getByRole("button", { name: "Create link" }),
    );
    expectSampleLink("app", 1);
    expect(within(dialog).getAllByRole("textbox")).toEqual([linkField()]);
    expect(dialog).not.toHaveTextContent(/snapshot|live|edit/i);
    expect(
      within(dialog)
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual(["Revoke link", "Done"]);

    await user.click(within(dialog).getByRole("button", { name: "Done" }));
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(result()).toHaveTextContent(
      "Preview only: made a read-only sample link for one published App. Its .invalid address opens nothing.",
    );
  });

  it("leaves the clipboard alone and only simulates revoking the sample link", async () => {
    const clipboardWrites = [
      vi.spyOn(window.navigator.clipboard, "write"),
      vi.spyOn(window.navigator.clipboard, "writeText"),
    ];
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Public link"));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Create link" }),
    );

    expectSampleLink("chat", 1);
    expect(within(shareDialog()).getByText(COPY_OFF)).toBeInTheDocument();
    expect(
      within(shareDialog()).queryByRole("button", { name: "Copy link" }),
    ).toBeNull();
    expect(shareDialog()).not.toHaveTextContent(/copied/i);
    expect(within(shareDialog()).queryByRole("status")).toBeNull();
    expect(within(shareDialog()).queryByRole("alert")).toBeNull();
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Done" }),
    );
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    expectSampleLink("chat", 1);
    expect(within(shareDialog()).getByText(COPY_OFF)).toBeInTheDocument();
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Revoke link" }),
    );
    expect(within(shareDialog()).getByRole("status")).toHaveTextContent(
      "Link revoked.",
    );
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Done" }),
    );
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(result()).toHaveTextContent("Preview only: nothing was revoked.");

    for (const spy of clipboardWrites) expect(spy).not.toHaveBeenCalled();
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(storedText()).not.toContain(".invalid");
  });

  it("leaves user and link management to owners and admins", async () => {
    const { user } = render(<MultiuserWalkthrough />);
    await user.click(step("Users and access"));
    await user.click(screen.getByRole("radio", { name: "User" }));

    expect(
      screen.getByText("Only admins can manage users"),
    ).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
    expect(screen.queryByText("casey.demo")).toBeNull();

    await user.click(step("Public link"));
    expect(screen.getByRole("radio", { name: "User" })).toBeChecked();
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    expect(
      within(shareDialog()).getByText(
        "Only the owner or an admin can create or revoke public links.",
      ),
    ).toBeInTheDocument();
    expect(
      within(shareDialog()).queryByRole("button", { name: "Create link" }),
    ).toBeNull();
    await user.click(
      within(shareDialog()).getByRole("button", { name: "Done" }),
    );

    await user.click(screen.getByRole("radio", { name: "Admin" }));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    expect(
      within(shareDialog()).getByRole("button", { name: "Create link" }),
    ).toBeEnabled();
  });
});
