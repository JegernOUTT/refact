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
    expect(username).toHaveAttribute("spellcheck", "false");
    expect(username).toBeRequired();
    expect(username.value).toBe("");

    expect(password.form).toBe(form);
    expect(password).toHaveAttribute("name", "password");
    expect(password).toHaveAttribute("type", "password");
    expect(password).toHaveAttribute("autocomplete", "current-password");
    expect(password).toBeRequired();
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
    expect(
      screen.getByText("No account yet? Ask an admin for an invite link."),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "Forgot your password? An admin can make you a reset link.",
      ),
    ).toBeInTheDocument();
    expect(screen.getAllByRole("button")).toEqual([
      screen.getByRole("button", { name: "Show password" }),
      screen.getByRole("button", { name: "Sign in" }),
    ]);
    expect(screen.queryAllByRole("link")).toHaveLength(0);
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

  it("does not submit empty credentials", async () => {
    const { user } = render(<SignInForm />);

    await user.click(screen.getByRole("button", { name: "Sign in" }));

    expect(submissions).toHaveLength(0);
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
