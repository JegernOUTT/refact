import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { render, screen, within } from "../../../utils/test-utils";
import { SignInForm } from "./SignInForm";

type Submission = {
  submitter: HTMLElement | null;
  preventedByForm: boolean;
  entries: [string, FormDataEntryValue][];
};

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
    entries: Array.from(new FormData(event.target).entries()),
  });
  event.preventDefault();
}

function getForm(): HTMLFormElement {
  const form = screen.getByRole("form", { name: "Sign in to Refact" });
  if (!(form instanceof HTMLFormElement)) {
    throw new Error("Sign-in form is not a native form element");
  }
  return form;
}

function getInput(label: string): HTMLInputElement {
  const input = screen.getByLabelText(label);
  if (!(input instanceof HTMLInputElement)) {
    throw new Error(`${label} is not a native input element`);
  }
  return input;
}

function getElement(node: Node | null, description: string): HTMLElement {
  if (!(node instanceof HTMLElement)) {
    throw new Error(`Expected ${description} to be an HTML element`);
  }
  return node;
}

function getFooter(): HTMLElement {
  return screen.getByText(
    /^No account yet\? Ask an admin for an invite link\./,
  );
}

function textLines(element: Element): string[] {
  return Array.from(element.childNodes)
    .map((node) => (node.nodeName === "BR" ? "\n" : node.textContent ?? ""))
    .join("")
    .split("\n");
}

function expectChildren(parent: Element, children: Element[]) {
  expect(parent.children).toHaveLength(children.length);
  children.forEach((child, index) => {
    expect(parent.children.item(index)).toBe(child);
  });
}

beforeEach(() => {
  submissions = [];
  document.addEventListener("submit", recordSubmission);
});

afterEach(() => {
  document.removeEventListener("submit", recordSubmission);
  window.history.replaceState(null, "", initialHref);
});

describe("SignInForm", () => {
  it("renders a labelled native form with password-manager field semantics", () => {
    render(<SignInForm />);

    expect(
      screen.getByRole("heading", { level: 1, name: "Sign in to Refact" }),
    ).toBeInTheDocument();
    const form = getForm();
    const username = getInput("Username");
    const password = getInput("Password");

    expect(username.form).toBe(form);
    expect(username).toHaveAttribute("name", "username");
    expect(username).toHaveAttribute("type", "text");
    expect(username).toHaveAttribute("autocomplete", "username");
    expect(username).toHaveAttribute("autocapitalize", "none");
    expect(username).toHaveAttribute("autocorrect", "off");
    expect(username).toHaveAttribute("spellcheck", "false");
    expect(username.value).toBe("");

    expect(password.form).toBe(form);
    expect(password).toHaveAttribute("name", "password");
    expect(password).toHaveAttribute("type", "password");
    expect(password).toHaveAttribute("autocomplete", "current-password");
    expect(password.value).toBe("");

    expect(Array.from(new FormData(form).keys())).toEqual([
      "username",
      "password",
    ]);
  });

  it("names the host and shows the admin guidance with no other actions", () => {
    render(<SignInForm />);

    expect(screen.getByText(window.location.host)).toBeInTheDocument();
    expect(
      screen.getByText("This browser stays signed in until you sign out."),
    ).toBeInTheDocument();
    expect(textLines(getFooter())).toEqual([
      "No account yet? Ask an admin for an invite link.",
      "Forgot your password? An admin can make you a reset link.",
    ]);
    expect(screen.getAllByRole("button")).toEqual([
      screen.getByRole("button", { name: "Show password" }),
      screen.getByRole("button", { name: "Sign in" }),
    ]);
    expect(screen.queryAllByRole("link")).toHaveLength(0);
  });

  it("arranges the branded header, form, note and help footer like the approved mockup", () => {
    render(<SignInForm failed />);

    const main = screen.getByRole("main");
    const heading = screen.getByRole("heading", {
      level: 1,
      name: "Sign in to Refact",
    });
    const header = getElement(heading.parentElement, "the header");
    const card = getElement(header.parentElement, "the card");
    const logo = getElement(header.firstElementChild, "the logo");
    const host = screen.getByText(window.location.host);
    const form = getForm();
    const username = getInput("Username");
    const usernameField = getElement(username.parentElement, "username field");
    const password = getInput("Password");
    const passwordControl = getElement(password.parentElement, "password box");
    const passwordField = getElement(
      passwordControl.parentElement,
      "password field",
    );
    const reveal = screen.getByRole("button", { name: "Show password" });
    const alert = within(form).getByRole("alert");
    const submit = within(form).getByRole("button", { name: "Sign in" });
    const note = getElement(
      screen.getByText("This browser stays signed in until you sign out.")
        .parentElement,
      "the sign-in note",
    );
    const footer = getFooter();

    expectChildren(main, [card, footer]);
    expectChildren(card, [header, form, note]);
    expectChildren(header, [logo, heading, host]);
    expectChildren(form, [usernameField, passwordField, alert, submit]);
    expectChildren(usernameField, [screen.getByText("Username"), username]);
    expectChildren(passwordField, [
      screen.getByText("Password"),
      passwordControl,
    ]);
    expectChildren(passwordControl, [password, reveal]);

    expect(logo).toHaveAttribute("aria-hidden", "true");
    expect(logo.querySelector("svg")).not.toBeNull();
    expect(note.tagName).toBe("P");
    expect(note.firstElementChild?.tagName.toLowerCase()).toBe("svg");
    expect(alert.querySelector("svg")).not.toBeNull();
    expect(reveal.querySelector("svg")).not.toBeNull();
    const icons = Array.from(main.querySelectorAll("svg"));
    expect(icons).toHaveLength(4);
    for (const icon of icons) {
      expect(icon.closest('[aria-hidden="true"]')).not.toBeNull();
    }
  });

  it.each([
    ["/", "/v1/auth/login"],
    ["/#/sign-in", "/v1/auth/login"],
    ["/p/demo-project/", "/p/demo-project/v1/auth/login"],
    ["/p/demo-project/#/sign-in", "/p/demo-project/v1/auth/login"],
  ])("posts from %s to the relative %s endpoint", (path, endpoint) => {
    window.history.pushState(null, "", path);
    render(<SignInForm />);
    const form = getForm();

    expect(form).toHaveAttribute("action", "v1/auth/login");
    expect(form).toHaveAttribute("method", "post");
    expect(form.method).toBe("post");
    expect(form.action).toBe(`${window.location.origin}${endpoint}`);
  });

  it("reveals the password without submitting and submits natively from Sign in", async () => {
    const { user } = render(<SignInForm />);
    const password = getInput("Password");
    const reveal = screen.getByRole("button", { name: "Show password" });
    const submit = screen.getByRole("button", { name: "Sign in" });

    expect(reveal).toHaveAttribute("type", "button");
    expect(reveal).toHaveAttribute("aria-controls", password.id);
    expect(reveal).toHaveAttribute("aria-pressed", "false");
    expect(submit).toHaveAttribute("type", "submit");

    await user.type(getInput("Username"), "Ada.Lovelace");
    await user.type(password, "correct horse battery");
    await user.click(reveal);

    expect(password).toHaveAttribute("type", "text");
    expect(password.value).toBe("correct horse battery");
    expect(reveal).toHaveAttribute("aria-pressed", "true");
    expect(submissions).toHaveLength(0);

    await user.click(reveal);

    expect(password).toHaveAttribute("type", "password");
    expect(reveal).toHaveAttribute("aria-pressed", "false");
    expect(submissions).toHaveLength(0);

    await user.click(submit);

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(submit);
    expect(submission.preventedByForm).toBe(false);
    expect(submission.entries).toEqual([
      ["username", "Ada.Lovelace"],
      ["password", "correct horse battery"],
    ]);
  });

  it("submits from the keyboard through the Sign in button", async () => {
    const { user } = render(<SignInForm />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), "correct horse battery{Enter}");

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(
      screen.getByRole("button", { name: "Sign in" }),
    );
    expect(submission.preventedByForm).toBe(false);
    expect(submission.entries).toEqual([
      ["username", "ada"],
      ["password", "correct horse battery"],
    ]);
  });

  it("posts blank credentials for the server to reject (intentional alignment with the approved noValidate mockup)", async () => {
    const { user } = render(<SignInForm />);
    const form = getForm();
    const submit = screen.getByRole("button", { name: "Sign in" });

    expect(form).toHaveAttribute("novalidate");
    expect(form.noValidate).toBe(true);
    expect(getInput("Username")).not.toBeRequired();
    expect(getInput("Password")).not.toBeRequired();

    await user.click(submit);

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(submit);
    expect(submission.preventedByForm).toBe(false);
    expect(submission.entries).toEqual([
      ["username", ""],
      ["password", ""],
    ]);
  });

  it("shows one generic failure only when indicated", () => {
    const { rerender } = render(<SignInForm />);

    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Wrong username or password."),
    ).not.toBeInTheDocument();

    rerender(<SignInForm failed />);

    const alerts = screen.getAllByRole("alert");
    expect(alerts).toHaveLength(1);
    expect(alerts[0]).toHaveTextContent(/^Wrong username or password\.$/);
    expect(within(getForm()).getByRole("alert")).toBe(alerts[0]);
  });

  it("does not keep typed credentials across remounts", async () => {
    const { user, unmount } = render(<SignInForm />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), "correct horse battery");
    unmount();
    render(<SignInForm />);

    expect(getInput("Username").value).toBe("");
    expect(getInput("Password").value).toBe("");
  });
});
