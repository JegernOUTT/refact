import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, within } from "../../../utils/test-utils";
import { ResetPasswordForm } from "./ResetPasswordForm";
import type { ResetPasswordStatus } from "./ResetPasswordForm";

type Submission = {
  submitter: HTMLElement | null;
  preventedByForm: boolean;
  entries: [string, FormDataEntryValue][];
};

const CODE = "v1.Rk9vYmFy_reset-Code~42";
const OTHER_CODE = "v1.T3RoZXI_reset-Code~43";
const UNAVAILABLE_MESSAGE =
  "This link is incomplete, expired or already used. Ask an admin for a new reset link.";
const NOTE =
  "Once your new password is saved, other sessions will be signed out.";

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
  const form = screen.getByRole("form", { name: "Choose a new password" });
  if (!(form instanceof HTMLFormElement)) {
    throw new Error("Reset form is not a native form element");
  }
  return form;
}

function getPassword(): HTMLInputElement {
  const input = screen.getByLabelText("New password");
  if (!(input instanceof HTMLInputElement)) {
    throw new Error("New password is not a native input element");
  }
  return input;
}

function getSignInLink(): HTMLAnchorElement {
  const links = screen.getAllByRole("link");
  expect(links).toHaveLength(1);
  const [link] = links;
  if (!(link instanceof HTMLAnchorElement)) {
    throw new Error("Sign-in link is not a native anchor element");
  }
  return link;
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

function attributesContaining(text: string): string[] {
  return Array.from(document.body.querySelectorAll("*")).flatMap((element) =>
    Array.from(element.attributes)
      .filter((attribute) => attribute.value.includes(text))
      .map(
        (attribute) => `${element.tagName.toLowerCase()}[${attribute.name}]`,
      ),
  );
}

function storedText(storage: Storage): string {
  return Array.from({ length: storage.length }, (_, index) => {
    const key = storage.key(index) ?? "";
    return `${key}=${storage.getItem(key) ?? ""}`;
  }).join("\n");
}

function expectNoActiveForm() {
  expect(document.querySelector("form")).toBeNull();
  expect(document.querySelector("input, select, textarea")).toBeNull();
  expect(screen.queryAllByRole("button")).toHaveLength(0);
}

function expectUnavailable() {
  expect(
    screen.getByRole("heading", { level: 1, name: "Reset link unavailable" }),
  ).toBeInTheDocument();
  const alerts = screen.getAllByRole("alert");
  expect(alerts).toHaveLength(1);
  expect(alerts[0].textContent).toBe(UNAVAILABLE_MESSAGE);
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  expectNoActiveForm();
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

describe("ResetPasswordForm", () => {
  it("renders a labelled native new-password form for a valid reset code", () => {
    render(<ResetPasswordForm code={CODE} />);

    expect(
      screen.getByRole("heading", { level: 1, name: "Choose a new password" }),
    ).toBeInTheDocument();
    const form = getForm();
    const password = getPassword();

    expect(form.noValidate).toBe(false);
    expect(password.form).toBe(form);
    expect(password).toHaveAttribute("name", "password");
    expect(password).toHaveAttribute("type", "password");
    expect(password).toHaveAttribute("autocomplete", "new-password");
    expect(password).toHaveAttribute("minlength", "8");
    expect(password).toBeRequired();
    expect(password).toHaveAccessibleDescription("At least 8 characters.");
    expect(password.value).toBe("");
    expect(Array.from(new FormData(form).keys())).toEqual(["password"]);

    expect(screen.getAllByRole("button")).toEqual([
      screen.getByRole("button", { name: "Show password" }),
      screen.getByRole("button", { name: "Save new password" }),
    ]);
    expect(
      screen.getByRole("button", { name: "Save new password" }),
    ).toBeEnabled();
    expect(screen.getByText(NOTE)).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it.each([
    ["/", "/"],
    [`/#/reset/${CODE}`, "/"],
    ["/p/demo-project/", "/p/demo-project/"],
    [`/p/demo-project/#/reset/${CODE}`, "/p/demo-project/"],
  ])("posts from %s to the reset endpoint under %s", (path, mount) => {
    window.history.pushState(null, "", path);
    render(<ResetPasswordForm code={CODE} />);
    const form = getForm();

    expect(form).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
    expect(form).toHaveAttribute("method", "post");
    expect(form.method).toBe("post");
    expect(form.action).toBe(
      `${window.location.origin}${mount}v1/auth/reset/${CODE}`,
    );
  });

  it.each(["...", "..a", "a.", "~", "Az09-._~"])(
    "keeps the unreserved code %s as one verbatim path segment",
    (code) => {
      window.history.pushState(null, "", "/p/demo-project/");
      render(<ResetPasswordForm code={code} />);
      const form = getForm();

      expect(form).toHaveAttribute("action", `v1/auth/reset/${code}`);
      expect(form.action).toBe(
        `${window.location.origin}/p/demo-project/v1/auth/reset/${code}`,
      );
    },
  );

  it("reveals the new password without submitting and then submits it natively", async () => {
    const { user } = render(<ResetPasswordForm code={CODE} />);
    const form = getForm();
    const password = getPassword();
    const reveal = screen.getByRole("button", { name: "Show password" });
    const submit = screen.getByRole("button", { name: "Save new password" });

    expect(reveal).toHaveAttribute("type", "button");
    expect(reveal).toHaveAttribute("aria-controls", password.id);
    expect(reveal).toHaveAttribute("aria-pressed", "false");
    expect(submit).toHaveAttribute("type", "submit");

    await user.type(password, "../../v1/admin");
    await user.click(reveal);

    expect(password).toHaveAttribute("type", "text");
    expect(password.value).toBe("../../v1/admin");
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
    expect(submission.entries).toEqual([["password", "../../v1/admin"]]);
    expect(form).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
  });

  it("blocks blank and too-short passwords natively and submits from the keyboard", async () => {
    const { user } = render(<ResetPasswordForm code={CODE} />);
    const password = getPassword();
    const submit = screen.getByRole("button", { name: "Save new password" });

    await user.click(submit);
    expect(submissions).toHaveLength(0);

    await user.type(password, "1234567{Enter}");
    expect(submissions).toHaveLength(0);

    await user.type(password, "8{Enter}");
    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(submit);
    expect(submission.preventedByForm).toBe(false);
    expect(submission.entries).toEqual([["password", "12345678"]]);
  });

  it("clears and masks the draft when the reset link changes directly", async () => {
    const draft = "draft for the first link";
    window.history.pushState(null, "", `/p/demo-project/#/reset/${CODE}`);
    const { user, rerender } = render(<ResetPasswordForm code={CODE} />);
    await user.type(getPassword(), draft);
    await user.click(screen.getByRole("button", { name: "Show password" }));
    expect(getPassword()).toHaveAttribute("type", "text");
    expect(getPassword().value).toBe(draft);

    window.history.pushState(null, "", `/p/demo-project/#/reset/${OTHER_CODE}`);
    rerender(<ResetPasswordForm code={OTHER_CODE} />);

    const form = getForm();
    const password = getPassword();
    expect(password.value).toBe("");
    expect(password).toHaveAttribute("type", "password");
    expect(
      screen.getByRole("button", { name: "Show password" }),
    ).toHaveAttribute("aria-pressed", "false");
    expect(screen.queryByDisplayValue(draft)).not.toBeInTheDocument();
    expect(form).toHaveAttribute("action", `v1/auth/reset/${OTHER_CODE}`);
    expect(form.action).toBe(
      `${window.location.origin}/p/demo-project/v1/auth/reset/${OTHER_CODE}`,
    );
    expect(attributesContaining(CODE)).toEqual([]);

    await user.click(screen.getByRole("button", { name: "Save new password" }));
    expect(submissions).toHaveLength(0);

    await user.type(password, "a fresh passphrase");
    await user.click(screen.getByRole("button", { name: "Save new password" }));
    expect(submissions).toHaveLength(1);
    expect(submissions[0].entries).toEqual([
      ["password", "a fresh passphrase"],
    ]);
  });

  it("keeps the draft and reveal state when the same link rerenders", async () => {
    const { user, rerender } = render(<ResetPasswordForm code={CODE} />);
    await user.type(getPassword(), "draft for this link");
    await user.click(screen.getByRole("button", { name: "Show password" }));

    rerender(<ResetPasswordForm code={CODE} />);
    rerender(<ResetPasswordForm account="ada.lovelace" code={CODE} />);
    rerender(
      <ResetPasswordForm account="ada.lovelace" code={CODE} status="error" />,
    );

    const password = getPassword();
    expect(password.value).toBe("draft for this link");
    expect(password).toHaveAttribute("type", "text");
    expect(
      screen.getByRole("button", { name: "Show password" }),
    ).toHaveAttribute("aria-pressed", "true");
    expect(getForm()).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
  });

  it("names the account only in the form and only when it is supplied", () => {
    const { rerender } = render(<ResetPasswordForm code={CODE} />);
    const heading = screen.getByRole("heading", {
      level: 1,
      name: "Choose a new password",
    });
    const header = getElement(heading.parentElement, "the header");
    const logo = getElement(header.firstElementChild, "the logo");
    const host = screen.getByText(window.location.host);

    expectChildren(header, [logo, heading, host]);

    rerender(<ResetPasswordForm account="ada.lovelace" code={CODE} />);

    const account = getElement(
      screen.getByText("ada.lovelace").parentElement,
      "the account line",
    );
    expect(account).toHaveTextContent(/^for ada\.lovelace$/);
    expectChildren(header, [logo, heading, account, host]);

    for (const status of ["pending", "unavailable"] as const) {
      rerender(
        <ResetPasswordForm
          account="ada.lovelace"
          code={CODE}
          status={status}
        />,
      );
      expect(document.body).not.toHaveTextContent("ada.lovelace");
    }
    rerender(<ResetPasswordForm account="ada.lovelace" code="a/b" />);
    expect(document.body).not.toHaveTextContent("ada.lovelace");
  });

  it.each([
    ["missing", undefined],
    ["empty", ""],
    ["dot-segment", "."],
    ["double dot-segment", ".."],
  ])(
    "shows a generic unavailable link without a form for a %s code",
    (_kind, code) => {
      render(<ResetPasswordForm code={code} />);

      expectUnavailable();
    },
  );

  it.each([
    "../SECRET-code",
    "SECRET-code/extra",
    "SECRET%2Fcode",
    "SECRET%2E%2E",
    "SECRET code",
    "SECRET#code",
    "SECRET?code",
    "SECRET\\code",
    "SECRET\ncode",
    "SECRETcodé",
  ])("refuses the unsafe code %j without echoing it", (code) => {
    window.history.pushState(null, "", "/p/demo-project/");
    render(<ResetPasswordForm code={code} />);

    expectUnavailable();
    expect(document.body).not.toHaveTextContent("SECRET");
    expect(attributesContaining("SECRET")).toEqual([]);
  });

  it.each(["pending", "error"] as const)(
    "lets an invalid code win over the %s status",
    (status) => {
      render(<ResetPasswordForm code="../SECRET" status={status} />);

      expectUnavailable();
      expect(attributesContaining("SECRET")).toEqual([]);
    },
  );

  it("shows the same generic state for a used or expired link without echoing the code", () => {
    window.history.pushState(null, "", `/p/demo-project/#/reset/${CODE}`);
    render(
      <ResetPasswordForm
        account="ada.lovelace"
        code={CODE}
        status="unavailable"
      />,
    );

    expectUnavailable();
    expect(document.body).not.toHaveTextContent(CODE);
    expect(attributesContaining(CODE)).toEqual([]);
  });

  it("announces a pending link check without an active form", () => {
    render(<ResetPasswordForm code={CODE} status="pending" />);

    expect(
      screen.getByRole("heading", { level: 1, name: "Choose a new password" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("status").textContent).toBe(
      "Checking your reset link…",
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expectNoActiveForm();
    expect(document.body).not.toHaveTextContent(CODE);
    expect(attributesContaining(CODE)).toEqual([]);
  });

  it("shows one generic server error inside the form without leaking the code", async () => {
    window.history.pushState(null, "", `/p/demo-project/#/reset/${CODE}`);
    const { user } = render(<ResetPasswordForm code={CODE} status="error" />);
    const form = getForm();
    const password = getPassword();
    const alerts = screen.getAllByRole("alert");

    expect(alerts).toHaveLength(1);
    expect(alerts[0].textContent).toBe(
      "Your new password was not saved. Try again.",
    );
    expect(within(form).getByRole("alert")).toBe(alerts[0]);
    expect(password).toHaveAttribute("type", "password");
    expect(password.value).toBe("");
    expect(document.body).not.toHaveTextContent(CODE);
    expect(attributesContaining(CODE)).toEqual(["form[action]"]);
    expect(form.action).toBe(
      `${window.location.origin}/p/demo-project/v1/auth/reset/${CODE}`,
    );

    await user.type(password, "a new passphrase");
    await user.click(screen.getByRole("button", { name: "Save new password" }));

    expect(submissions).toHaveLength(1);
    expect(submissions[0].preventedByForm).toBe(false);
    expect(submissions[0].entries).toEqual([["password", "a new passphrase"]]);
  });

  it.each<[string, string, ResetPasswordStatus]>([
    ["/", "/", "ready"],
    [`/p/demo-project/#/reset/${CODE}`, "/p/demo-project/", "ready"],
    ["/p/demo-project/", "/p/demo-project/", "pending"],
    [`/p/demo-project/#/reset/${CODE}`, "/p/demo-project/", "unavailable"],
    ["/", "/", "error"],
  ])(
    "links from %s back to sign-in under %s when %s",
    (path, mount, status) => {
      window.history.pushState(null, "", path);
      render(<ResetPasswordForm code={CODE} status={status} />);
      const link = getSignInLink();

      expect(link).toHaveAccessibleName("Back to sign in");
      expect(link).toHaveAttribute("href", "#/sign-in");
      expect(link.href).toBe(`${window.location.origin}${mount}#/sign-in`);
    },
  );

  it("arranges the branded header, form, note and footer like the sign-in card", () => {
    render(
      <ResetPasswordForm account="ada.lovelace" code={CODE} status="error" />,
    );

    const main = screen.getByRole("main");
    const heading = screen.getByRole("heading", {
      level: 1,
      name: "Choose a new password",
    });
    const header = getElement(heading.parentElement, "the header");
    const card = getElement(header.parentElement, "the card");
    const logo = getElement(header.firstElementChild, "the logo");
    const account = getElement(
      screen.getByText("ada.lovelace").parentElement,
      "the account line",
    );
    const host = screen.getByText(window.location.host);
    const form = getForm();
    const password = getPassword();
    const passwordControl = getElement(password.parentElement, "password box");
    const field = getElement(passwordControl.parentElement, "password field");
    const reveal = screen.getByRole("button", { name: "Show password" });
    const alert = within(form).getByRole("alert");
    const submit = within(form).getByRole("button", {
      name: "Save new password",
    });
    const note = getElement(
      screen.getByText(NOTE).parentElement,
      "the sessions note",
    );
    const footer = getElement(getSignInLink().parentElement, "the footer");

    expectChildren(main, [card, footer]);
    expectChildren(card, [header, form, note]);
    expectChildren(header, [logo, heading, account, host]);
    expectChildren(form, [field, alert, submit]);
    expectChildren(field, [
      screen.getByText("New password"),
      passwordControl,
      screen.getByText("At least 8 characters."),
    ]);
    expectChildren(passwordControl, [password, reveal]);

    expect(logo).toHaveAttribute("aria-hidden", "true");
    expect(logo.querySelector("svg")).not.toBeNull();
    expect(note.firstElementChild?.tagName.toLowerCase()).toBe("svg");
    const icons = Array.from(main.querySelectorAll("svg"));
    expect(icons).toHaveLength(4);
    for (const icon of icons) {
      expect(icon.closest('[aria-hidden="true"]')).not.toBeNull();
    }
  });

  it("keeps the code and password out of storage, logs and the network", async () => {
    const consoleSpies = (
      ["debug", "error", "info", "log", "warn"] as const
    ).map((method) => vi.spyOn(console, method));
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user, rerender } = render(<ResetPasswordForm code={CODE} />);

    await user.type(getPassword(), "correct horse battery");
    await user.click(screen.getByRole("button", { name: "Show password" }));
    await user.click(screen.getByRole("button", { name: "Save new password" }));
    for (const status of ["error", "pending", "unavailable"] as const) {
      rerender(<ResetPasswordForm code={CODE} status={status} />);
    }

    expect(submissions).toHaveLength(1);
    for (const spy of consoleSpies) {
      expect(spy).not.toHaveBeenCalled();
    }
    expect(fetchSpy).not.toHaveBeenCalled();
    for (const storage of [window.localStorage, window.sessionStorage]) {
      expect(storedText(storage)).not.toContain(CODE);
      expect(storedText(storage)).not.toContain("correct horse battery");
    }
  });
});
