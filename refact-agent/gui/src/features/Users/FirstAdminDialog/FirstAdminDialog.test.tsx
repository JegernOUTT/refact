import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, within } from "../../../utils/test-utils";
import type { UsersViewer } from "../UsersPanel";
import { FirstAdminDialog } from "./FirstAdminDialog";
import type { FirstAdminDialogProps } from "./FirstAdminDialog";

type Submission = {
  submitter: HTMLElement | null;
  preventedByForm: boolean;
  action: string;
  method: string;
  entries: [string, FormDataEntryValue][];
};

type User = ReturnType<typeof render>["user"];

const TITLE = "Create your admin account";
const PASSWORD = "correct horse battery";
const FAILURE =
  "Could not turn on multi-user mode. Check the username and password, then try again.";
const RETARGETED =
  "Nothing was sent because this page changed. Close this and try again.";
const OWNER: UsersViewer = { kind: "owner", accountId: null };
const initialHref = window.location.href;
let submissions: Submission[] = [];

function recordSubmission(event: Event) {
  if (
    !(event instanceof SubmitEvent) ||
    !(event.target instanceof HTMLFormElement)
  ) {
    throw new Error("Expected a native form submit event");
  }
  submissions.push({
    submitter: event.submitter,
    preventedByForm: event.defaultPrevented,
    action: event.target.action,
    method: event.target.method,
    entries: Array.from(new FormData(event.target).entries()),
  });
  event.preventDefault();
}

function dialogProps(
  overrides: Partial<FirstAdminDialogProps> = {},
): FirstAdminDialogProps {
  return {
    open: true,
    onOpenChange: vi.fn(),
    viewer: OWNER,
    enablement: "available",
    ...overrides,
  };
}

function ControlledDialog(
  props: Omit<FirstAdminDialogProps, "open" | "onOpenChange">,
) {
  const [open, setOpen] = useState(true);
  return (
    <>
      <button onClick={() => setOpen(true)} type="button">
        Set up multi-user mode
      </button>
      <FirstAdminDialog {...props} onOpenChange={setOpen} open={open} />
    </>
  );
}

function getDialog(): HTMLElement {
  return screen.getByRole("dialog", { name: TITLE });
}

function getInput(label: string): HTMLInputElement {
  const input = screen.getByLabelText(label);
  if (!(input instanceof HTMLInputElement)) {
    throw new Error(`${label} is not a native input element`);
  }
  return input;
}

function getForm(): HTMLFormElement {
  const form = getInput("Password").form;
  if (form === null) {
    throw new Error("The password field has no form");
  }
  return form;
}

function getReveal(): HTMLElement {
  return screen.getByRole("button", { name: "Show password" });
}

function getSubmit(): HTMLButtonElement {
  const submit = screen.getByRole("button", { name: "Turn on and sign in" });
  if (!(submit instanceof HTMLButtonElement)) {
    throw new Error("Turn on and sign in is not a native button");
  }
  return submit;
}

function getElement(node: Node | null, description: string): HTMLElement {
  if (!(node instanceof HTMLElement)) {
    throw new Error(`Expected ${description} to be an HTML element`);
  }
  return node;
}

function expectChildren(parent: Element, children: Element[]) {
  expect(parent.children).toHaveLength(children.length);
  children.forEach((child, index) => {
    expect(parent.children.item(index)).toBe(child);
  });
}

function storedText(storage: Storage): string {
  return Array.from({ length: storage.length }, (_, index) => {
    const key = storage.key(index) ?? "";
    return `${key}=${storage.getItem(key) ?? ""}`;
  }).join("\n");
}

async function fillDraft(user: User) {
  await user.clear(getInput("Username"));
  await user.type(getInput("Username"), "grace");
  await user.type(getInput("Password"), PASSWORD);
  await user.click(getReveal());
  expect(getInput("Password")).toHaveAttribute("type", "text");
}

function expectFreshForm(username: string) {
  const password = getInput("Password");
  expect(getInput("Username").value).toBe(username);
  expect(password.value).toBe("");
  expect(password).toHaveAttribute("type", "password");
  expect(getReveal()).toHaveAttribute("aria-pressed", "false");
}

function expectNoForm(notice: string) {
  const dialog = getDialog();
  expect(within(dialog).getByText(notice)).toBeInTheDocument();
  expect(dialog.querySelector("form")).toBeNull();
  expect(dialog.querySelector("input")).toBeNull();
  expect(
    within(dialog)
      .getAllByRole("button")
      .map((button) => button.textContent),
  ).toEqual(["Close"]);
}

beforeEach(() => {
  submissions = [];
  document.addEventListener("submit", recordSubmission);
});

afterEach(() => {
  document.removeEventListener("submit", recordSubmission);
  window.history.replaceState(null, "", initialHref);
  vi.restoreAllMocks();
});

describe("FirstAdminDialog", () => {
  it("gives the owner a labelled native form laid out like the mockup", () => {
    render(<FirstAdminDialog {...dialogProps()} />);

    const dialog = getDialog();
    const heading = screen.getByRole("heading", { level: 2, name: TITLE });
    const description = screen.getByText(
      "Multi-user mode needs an admin. This browser signs in right away and stays signed in.",
    );
    const form = getForm();
    const username = getInput("Username");
    const password = getInput("Password");
    const reveal = getReveal();
    const cancel = screen.getByRole("button", { name: "Cancel" });
    const submit = getSubmit();

    expect(dialog).toHaveAccessibleDescription(description.textContent ?? "");
    expect(form).toHaveAttribute("action", "v1/auth/enable");
    expect(form).toHaveAttribute("method", "post");
    expect(form.method).toBe("post");
    expect(form.noValidate).toBe(false);
    expect(form.id).not.toBe("");

    expect(username).toHaveAttribute("name", "username");
    expect(username).toHaveAttribute("type", "text");
    expect(username).toHaveAttribute("autocomplete", "username");
    expect(username).toHaveAttribute("autocapitalize", "none");
    expect(username).toHaveAttribute("spellcheck", "false");
    expect(username).toBeRequired();
    expect(username.value).toBe("");
    expect(username).not.toHaveAttribute("aria-describedby");

    expect(password).toHaveAttribute("name", "password");
    expect(password).toHaveAttribute("type", "password");
    expect(password).toHaveAttribute("autocomplete", "new-password");
    expect(password).toBeRequired();
    expect(password).not.toHaveAttribute("minlength");
    expect(password.value).toBe("");
    expect(password).not.toHaveAccessibleDescription();

    expect(reveal).toHaveAttribute("type", "button");
    expect(reveal).toHaveAttribute("aria-controls", password.id);
    expect(reveal).toHaveAttribute("aria-pressed", "false");
    expect(cancel).toHaveAttribute("type", "button");
    expect(submit).toHaveAttribute("type", "submit");
    expect(submit).toHaveAttribute("form", form.id);
    expect(submit.form?.id).toBe(form.id);
    expect(Array.from(new FormData(form).keys())).toEqual([
      "username",
      "password",
    ]);

    const header = getElement(heading.parentElement, "dialog header");
    const body = getElement(header.nextElementSibling, "dialog body");
    const footer = getElement(body.nextElementSibling, "dialog footer");
    const actions = getElement(cancel.parentElement, "dialog actions");
    const usernameField = getElement(username.parentElement, "username field");
    const passwordControl = getElement(
      password.parentElement,
      "password control",
    );
    const passwordField = getElement(
      passwordControl.parentElement,
      "password field",
    );
    expectChildren(dialog, [header, body, footer]);
    expectChildren(header, [heading, description]);
    expectChildren(body, [form]);
    expectChildren(form, [usernameField, passwordField]);
    expectChildren(usernameField, [screen.getByText("Username"), username]);
    expectChildren(passwordField, [
      screen.getByText("Password"),
      passwordControl,
    ]);
    expectChildren(passwordControl, [password, reveal]);
    expectChildren(footer, [actions]);
    expectChildren(actions, [cancel, submit]);
    expect(screen.queryByText("Suggested from your system user name.")).toBe(
      null,
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("prefills a suggested username with its hint only when one is supplied", () => {
    const { rerender } = render(
      <FirstAdminDialog {...dialogProps({ suggestedUsername: "ada" })} />,
    );

    expect(getInput("Username").value).toBe("ada");
    expect(getInput("Username")).toHaveAccessibleDescription(
      "Suggested from your system user name.",
    );

    rerender(<FirstAdminDialog {...dialogProps({ open: false })} />);
    rerender(<FirstAdminDialog {...dialogProps({ suggestedUsername: "" })} />);

    expect(getInput("Username").value).toBe("");
    expect(
      screen.queryByText("Suggested from your system user name."),
    ).not.toBeInTheDocument();
  });

  it("ignores a suggestion that arrives after the form mounted", () => {
    const props = dialogProps();
    const { rerender } = render(<FirstAdminDialog {...props} />);

    rerender(<FirstAdminDialog {...props} suggestedUsername="bob" />);

    expect(getInput("Username").value).toBe("");
    expect(getInput("Username")).not.toHaveAttribute("aria-describedby");
    expect(
      screen.queryByText("Suggested from your system user name."),
    ).not.toBeInTheDocument();
  });

  it.each([
    ["/", "/v1/auth/enable"],
    ["/#/settings", "/v1/auth/enable"],
    ["/p/demo-project/", "/p/demo-project/v1/auth/enable"],
    ["/p/demo-project/?page=users#/settings", "/p/demo-project/v1/auth/enable"],
  ])("posts from %s to the relative %s endpoint", (path, endpoint) => {
    window.history.pushState(null, "", path);
    render(<FirstAdminDialog {...dialogProps()} />);
    const form = getForm();

    expect(form).toHaveAttribute("action", "v1/auth/enable");
    expect(form.action).toBe(`${window.location.origin}${endpoint}`);
  });

  it.each(["/p/demo-project/nested/", "/settings/", "/p/demo-project"])(
    "shows no form at the unsupported mount %s",
    (path) => {
      window.history.pushState(null, "", path);
      render(<FirstAdminDialog {...dialogProps()} />);

      expectNoForm("Multi-user mode can’t be turned on here right now.");
    },
  );

  it.each<[string, UsersViewer]>([
    [
      "an admin account",
      { kind: "account", accountId: "acc-1", role: "admin" },
    ],
    ["an ordinary user", { kind: "account", accountId: "acc-2", role: "user" }],
    ["a signed-out visitor", { kind: "unauthenticated" }],
  ])("shows %s no form because only the owner may enable", (_, viewer) => {
    render(
      <FirstAdminDialog
        {...dialogProps({ viewer, suggestedUsername: "ada" })}
      />,
    );

    expectNoForm("Only the owner can turn on multi-user mode.");
  });

  it("shows the owner no form while enablement is unavailable", () => {
    render(
      <FirstAdminDialog {...dialogProps({ enablement: "unavailable" })} />,
    );

    expectNoForm("Multi-user mode can’t be turned on here right now.");
  });

  it("reveals and cancels without submitting, and reopens masked and empty", async () => {
    const { user } = render(
      <ControlledDialog
        enablement="available"
        suggestedUsername="ada"
        viewer={OWNER}
      />,
    );

    await fillDraft(user);
    expect(getReveal()).toHaveAttribute("aria-pressed", "true");
    expect(getInput("Password").value).toBe(PASSWORD);

    await user.click(screen.getByRole("button", { name: "Cancel" }));

    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.queryByDisplayValue(PASSWORD)).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Set up multi-user mode" }),
    );

    expectFreshForm("ada");
    expect(submissions).toHaveLength(0);
  });

  it("blocks an empty password but posts a single space unchanged", async () => {
    const { user } = render(<FirstAdminDialog {...dialogProps()} />);
    await user.type(getInput("Username"), "7z");
    await user.click(getSubmit());
    expect(submissions).toHaveLength(0);

    await user.type(getInput("Password"), " ");
    await user.click(getSubmit());
    expect(submissions).toHaveLength(1);
    expect(submissions[0].preventedByForm).toBe(false);
    expect(submissions[0].entries).toEqual([
      ["username", "7z"],
      ["password", " "],
    ]);
  });

  it.each<[string, RegExp]>([
    ["a", /2 to 32/],
    ["a".repeat(33), /2 to 32/],
    ["_ada", /Start your username/],
    ["rené", /Use only A–Z/],
    ["ada ", /Use only A–Z/],
    ["OwNeR", /reserved/],
    ["Fern-12345678", /chat alias/],
  ])("explains invalid %s and keeps the draft", async (name, reason) => {
    const { user } = render(
      <FirstAdminDialog {...dialogProps({ suggestedUsername: name })} />,
    );
    await user.type(getInput("Password"), "draft");
    await user.click(getSubmit());

    expect(submissions).toMatchObject([{ preventedByForm: true }]);
    expect(getInput("Username")).toHaveFocus();
    expect(getInput("Username")).toHaveValue(name);
    expect(getInput("Username")).toHaveAttribute("aria-invalid", "true");
    expect(getInput("Username")).toHaveAccessibleDescription(reason);
    expect(screen.getByRole("alert")).toHaveTextContent(reason);
    expect(getInput("Password")).toHaveValue("draft");
    expect(getDialog()).not.toHaveTextContent("draft");
  });

  it("submits natively through Turn on and sign in and leaves the outcome to the server", async () => {
    const consoleSpies = (
      ["log", "info", "warn", "error", "debug"] as const
    ).map((method) => vi.spyOn(console, method));
    const props = dialogProps({ suggestedUsername: "ada" });
    const { user, store } = render(<FirstAdminDialog {...props} />);
    const submit = getSubmit();

    await user.type(getInput("Password"), PASSWORD);
    await user.click(getReveal());
    expect(submissions).toHaveLength(0);

    await user.click(submit);

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(submit);
    expect(submission.preventedByForm).toBe(false);
    expect(submission.method).toBe("post");
    expect(submission.action).toBe(`${window.location.origin}/v1/auth/enable`);
    expect(submission.entries).toEqual([
      ["username", "ada"],
      ["password", PASSWORD],
    ]);
    expect(props.onOpenChange).not.toHaveBeenCalled();
    expect(getDialog()).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(window.location.href).toBe(initialHref);
    expect(JSON.stringify(store.getState())).not.toContain(PASSWORD);
    expect(storedText(window.localStorage)).not.toContain(PASSWORD);
    expect(storedText(window.sessionStorage)).not.toContain(PASSWORD);
    for (const spy of consoleSpies) {
      expect(spy.mock.calls.flat().map(String).join(" ")).not.toContain(
        PASSWORD,
      );
    }
  });

  it("keeps the draft across a same-context rerender with a new suggestion or a generic failure", async () => {
    const props = dialogProps({ suggestedUsername: "ada" });
    const { user, rerender } = render(<FirstAdminDialog {...props} />);

    rerender(<FirstAdminDialog {...props} suggestedUsername="bob" />);
    expect(getInput("Username").value).toBe("ada");

    await fillDraft(user);
    const username = getInput("Username");
    const password = getInput("Password");

    rerender(<FirstAdminDialog {...props} suggestedUsername="carol" />);

    expect(getInput("Username")).toBe(username);
    expect(username.value).toBe("grace");
    expect(getInput("Password")).toBe(password);
    expect(password.value).toBe(PASSWORD);
    expect(password).toHaveAttribute("type", "text");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    rerender(<FirstAdminDialog {...props} failed suggestedUsername="carol" />);

    const alerts = screen.getAllByRole("alert");
    expect(alerts).toHaveLength(1);
    expect(alerts[0]).toHaveTextContent(FAILURE);
    expect(alerts[0].textContent).toBe(FAILURE);
    expect(within(getForm()).getByRole("alert")).toBe(alerts[0]);
    expect(username.value).toBe("grace");
    expect(password.value).toBe(PASSWORD);
    expect(getSubmit()).toBeEnabled();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(props.onOpenChange).not.toHaveBeenCalled();
    expect(submissions).toHaveLength(0);
  });

  it("discards the password and reveal state when the owner identity or mount changes", async () => {
    const props = dialogProps({ suggestedUsername: "ada" });
    const { user, rerender } = render(<FirstAdminDialog {...props} />);
    await fillDraft(user);
    const before = getInput("Password");

    const linkedOwner: UsersViewer = { kind: "owner", accountId: "acc-1" };
    rerender(<FirstAdminDialog {...props} viewer={linkedOwner} />);

    expect(getInput("Password")).not.toBe(before);
    expectFreshForm("ada");

    await fillDraft(user);
    window.history.pushState(null, "", "/p/demo-project/");
    rerender(<FirstAdminDialog {...props} viewer={linkedOwner} />);

    expectFreshForm("ada");
    expect(getForm().action).toBe(
      `${window.location.origin}/p/demo-project/v1/auth/enable`,
    );
    expect(submissions).toHaveLength(0);
  });

  it.each<[string, Partial<FirstAdminDialogProps>]>([
    [
      "authority",
      { viewer: { kind: "account", accountId: "acc-1", role: "admin" } },
    ],
    ["enablement", { enablement: "unavailable" }],
  ])(
    "discards the password when %s is lost and starts fresh when it returns",
    async (_, lost) => {
      const props = dialogProps({ suggestedUsername: "ada" });
      const { user, rerender } = render(<FirstAdminDialog {...props} />);
      await fillDraft(user);

      rerender(<FirstAdminDialog {...props} {...lost} />);

      expect(screen.queryByLabelText("Password")).not.toBeInTheDocument();
      expect(screen.queryByDisplayValue(PASSWORD)).not.toBeInTheDocument();

      rerender(<FirstAdminDialog {...props} />);

      expectFreshForm("ada");
      expect(submissions).toHaveLength(0);
    },
  );

  it("keys the draft to the caller's setup identity and not to the suggestion", async () => {
    const props = dialogProps({
      setupIdentity: "engine-a",
      suggestedUsername: "ada",
    });
    const { user, rerender } = render(<FirstAdminDialog {...props} />);
    await fillDraft(user);
    const password = getInput("Password");

    rerender(<FirstAdminDialog {...props} suggestedUsername="bob" />);

    expect(getInput("Password")).toBe(password);
    expect(getInput("Username").value).toBe("grace");
    expect(password.value).toBe(PASSWORD);
    expect(password).toHaveAttribute("type", "text");

    rerender(
      <FirstAdminDialog
        {...props}
        setupIdentity="engine-b"
        suggestedUsername="bob"
      />,
    );

    expect(getInput("Password")).not.toBe(password);
    expectFreshForm("bob");
    expect(submissions).toHaveLength(0);
  });

  it.each([
    ["/p/alpha/", "/p/beta/"],
    ["/p/alpha/", "/"],
    ["/", "/p/alpha/"],
    ["/p/alpha/", "/p/alpha/nested/"],
    ["/p/alpha/", "/p/alpha/users"],
    ["/", "/settings/"],
    ["/", "/index.html"],
  ])(
    "blocks the native post from %s after the page moved to %s without a rerender",
    async (from, to) => {
      window.history.pushState(null, "", from);
      const props = dialogProps({ suggestedUsername: "ada" });
      const { user } = render(<FirstAdminDialog {...props} />);
      await fillDraft(user);
      const submit = getSubmit();

      window.history.replaceState(null, "", to);
      await user.click(submit);

      expect(submissions).toHaveLength(1);
      expect(submissions[0].submitter).toBe(submit);
      expect(submissions[0].preventedByForm).toBe(true);
      expect(window.location.pathname).toBe(to);
      expect(screen.queryByDisplayValue(PASSWORD)).not.toBeInTheDocument();
      expect(screen.getByRole("alert").textContent).toBe(RETARGETED);
      expectNoForm(RETARGETED);
      expect(props.onOpenChange).not.toHaveBeenCalled();
    },
  );

  it.each([
    "/p/other-project/v1/auth/enable",
    "https://elsewhere.example/v1/auth/enable",
  ])(
    "blocks the native post when the form action was changed to %s",
    async (action) => {
      const props = dialogProps({ suggestedUsername: "ada" });
      const { user } = render(<FirstAdminDialog {...props} />);
      await fillDraft(user);

      getForm().setAttribute("action", action);
      await user.click(getSubmit());

      expect(submissions).toHaveLength(1);
      expect(submissions[0].preventedByForm).toBe(true);
      expect(screen.queryByDisplayValue(PASSWORD)).not.toBeInTheDocument();
      expectNoForm(RETARGETED);
    },
  );

  it("blocks the native post at another mount even when the action still resolves to the captured endpoint", async () => {
    window.history.pushState(null, "", "/p/alpha/");
    const props = dialogProps({ suggestedUsername: "ada" });
    const { user } = render(<FirstAdminDialog {...props} />);
    await fillDraft(user);

    getForm().setAttribute("action", "/p/alpha/v1/auth/enable");
    window.history.replaceState(null, "", "/p/beta/");
    await user.click(getSubmit());

    expect(submissions).toHaveLength(1);
    expect(submissions[0].action).toBe(
      `${window.location.origin}/p/alpha/v1/auth/enable`,
    );
    expect(submissions[0].preventedByForm).toBe(true);
    expect(screen.queryByDisplayValue(PASSWORD)).not.toBeInTheDocument();
    expectNoForm(RETARGETED);
  });

  it("keeps a same-mount submit native after only the query or hash changed", async () => {
    window.history.pushState(null, "", "/p/demo-project/");
    const props = dialogProps({ suggestedUsername: "ada" });
    const { user } = render(<FirstAdminDialog {...props} />);
    const submit = getSubmit();
    await user.type(getInput("Password"), PASSWORD);

    window.history.replaceState(
      null,
      "",
      "/p/demo-project/?page=users#/settings",
    );
    await user.click(submit);

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(submit);
    expect(submission.preventedByForm).toBe(false);
    expect(submission.action).toBe(
      `${window.location.origin}/p/demo-project/v1/auth/enable`,
    );
    expect(submission.entries).toEqual([
      ["username", "ada"],
      ["password", PASSWORD],
    ]);
    expect(getInput("Password").value).toBe(PASSWORD);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("keeps the blocked notice until the dialog closes, then starts fresh at the live mount", async () => {
    window.history.pushState(null, "", "/p/alpha/");
    const { user, rerender } = render(
      <ControlledDialog
        enablement="available"
        suggestedUsername="ada"
        viewer={OWNER}
      />,
    );
    await fillDraft(user);

    window.history.replaceState(null, "", "/p/beta/");
    await user.click(getSubmit());
    rerender(
      <ControlledDialog
        enablement="available"
        suggestedUsername="bob"
        viewer={OWNER}
      />,
    );

    expectNoForm(RETARGETED);

    await user.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "Set up multi-user mode" }),
    );

    expectFreshForm("bob");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    const submit = getSubmit();
    await user.type(getInput("Password"), PASSWORD);
    await user.click(submit);

    expect(submissions).toHaveLength(2);
    expect(submissions[0].preventedByForm).toBe(true);
    expect(submissions[1].submitter).toBe(submit);
    expect(submissions[1].preventedByForm).toBe(false);
    expect(submissions[1].action).toBe(
      `${window.location.origin}/p/beta/v1/auth/enable`,
    );
  });
});
