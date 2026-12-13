import { render as renderAlone } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { Avatar } from "../../../components/ui";
import { render, screen, within } from "../../../utils/test-utils";
import { parseAuthRoute } from "../authRoute";
import { JoinForm } from "./JoinForm";
import type { JoinInvite, JoinReadyInvite } from "./JoinForm";
import styles from "./JoinForm.module.css";

type Submission = {
  action: string | null;
  submitter: HTMLElement | null;
  preventedByForm: boolean;
  entries: [string, FormDataEntryValue][];
};

const MINUTE = 60;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
const CODE = "K7QM-2XPA";
const HASH = `#/invite/${CODE}`;
const CODE_B = "Q3ZT-8LNC";
const HASH_B = `#/invite/${CODE_B}`;
const PASSWORD = "hunter2-correct-horse";
const USERNAME_HELP =
  "2–32 ASCII letters, digits, dots, dashes or underscores, starting with a letter or digit.";
const FAILURE =
  "Could not create your account. Check the username and password, then try again.";
const STAY = "After joining you stay signed in on this browser.";
const READY: JoinReadyInvite = {
  status: "ready",
  code: CODE,
  role: "user",
  inviter: "maria-k",
  usesLeft: 1,
  expiresInSeconds: 6 * DAY + 5 * HOUR,
};
const READY_B: JoinReadyInvite = {
  status: "ready",
  code: CODE_B,
  role: "admin",
  inviter: "sam.lee",
  usesLeft: 3,
};
const CHECKING = "Checking your invite link…";
const UNUSABLE = "This invite link can't be used";
const UNUSABLE_DETAIL =
  "It may have been used or revoked, or it may have expired.";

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
    action: event.target.getAttribute("action"),
    submitter: event.submitter,
    preventedByForm: event.defaultPrevented,
    entries: Array.from(new FormData(event.target).entries()),
  });
  event.preventDefault();
}

function getElement(node: Node | null, description: string): HTMLElement {
  if (!(node instanceof HTMLElement)) {
    throw new Error(`Expected ${description} to be an HTML element`);
  }
  return node;
}

function getForm(): HTMLFormElement {
  const form = screen.getByRole("form", { name: "Join Refact" });
  if (!(form instanceof HTMLFormElement)) {
    throw new Error("Join form is not a native form element");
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

function getCard(title: string): HTMLElement {
  const heading = screen.getByRole("heading", { level: 1, name: title });
  const header = getElement(heading.parentElement, "the header");
  return getElement(header.parentElement, "the card");
}

function getIdentity() {
  const hint = screen.getByText("Your avatar is generated from your username.");
  const text = getElement(hint.parentElement, "the identity text");
  const identity = getElement(text.parentElement, "the identity preview");
  return {
    identity,
    text,
    avatar: getElement(identity.firstElementChild, "the preview avatar"),
    name: getElement(text.firstElementChild, "the preview name"),
  };
}

function getNote(): HTMLElement {
  return getElement(
    screen.getByText(new RegExp(`${STAY.replace(/\./g, "\\.")}$`))
      .parentElement,
    "the link note",
  );
}

function avatarMarkup(name: string, size: "sm" | "xl"): string {
  const { container, unmount } = renderAlone(
    <Avatar decorative kind="person" name={name} size={size} />,
  );
  const markup = container.innerHTML;
  unmount();
  return markup;
}

function expectChildren(parent: Element, children: Element[]) {
  expect(parent.children).toHaveLength(children.length);
  children.forEach((child, index) => {
    expect(parent.children.item(index)).toBe(child);
  });
}

function expectNoJoinForm(container: HTMLElement) {
  expect(container.querySelector("form")).toBeNull();
  expect(container.querySelector("input")).toBeNull();
  expect(screen.queryAllByRole("button")).toHaveLength(0);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(
    screen.queryByText("Create account and sign in"),
  ).not.toBeInTheDocument();
}

function expectSignInLink() {
  const links = screen.getAllByRole("link");
  expect(links).toHaveLength(1);
  const [link] = links;
  expect(link).toHaveAccessibleName("I already have an account");
  expect(link).toHaveAttribute("href", "#/sign-in");
  expect(parseAuthRoute(link.getAttribute("href") ?? "")).toEqual({
    type: "sign-in",
  });
  return link;
}

function expectChecking(container: HTMLElement) {
  expect(
    within(getCard("Join Refact")).getByRole("status", { name: CHECKING }),
  ).toBeInTheDocument();
  expectNoJoinForm(container);
  expectSignInLink();
  for (const fragment of ["K7QM", "2XPA", "k7qm", "2xpa", "Q3ZT", "8LNC"]) {
    expect(document.body.innerHTML).not.toContain(fragment);
  }
}

beforeEach(() => {
  submissions = [];
  document.addEventListener("submit", recordSubmission);
});

afterEach(() => {
  document.removeEventListener("submit", recordSubmission);
  window.history.replaceState(null, "", initialHref);
});

describe("JoinForm", () => {
  it("renders a labelled native POST form with new-account field semantics", () => {
    render(<JoinForm hash={HASH} invite={READY} />);

    const form = getForm();
    const username = getInput("Username");
    const password = getInput("Password");

    expect(form).toHaveAttribute("method", "post");
    expect(form.method).toBe("post");
    expect(form).toHaveAttribute("action", `v1/auth/invite/${CODE}`);
    expect(form.noValidate).toBe(false);

    expect(username.form).toBe(form);
    expect(username).toHaveAttribute("name", "username");
    expect(username).toHaveAttribute("type", "text");
    expect(username).toHaveAttribute("autocomplete", "username");
    expect(username).toHaveAttribute("autocapitalize", "none");
    expect(username).toHaveAttribute("autocorrect", "off");
    expect(username).toHaveAttribute("spellcheck", "false");
    expect(username).toBeRequired();
    expect(username).toHaveAccessibleDescription(USERNAME_HELP);
    expect(username.value).toBe("");

    expect(password.form).toBe(form);
    expect(password).toHaveAttribute("name", "password");
    expect(password).toHaveAttribute("type", "password");
    expect(password).toHaveAttribute("autocomplete", "new-password");
    expect(password).toBeRequired();
    expect(password).not.toHaveAttribute("minlength");
    expect(password).not.toHaveAccessibleDescription();
    expect(password.value).toBe("");

    expect(Array.from(new FormData(form).keys())).toEqual([
      "username",
      "password",
    ]);
    expect(screen.getAllByRole("button")).toEqual([
      screen.getByRole("button", { name: "Show password" }),
      screen.getByRole("button", { name: "Create account and sign in" }),
    ]);
    expect(screen.queryAllByRole("link")).toHaveLength(0);
  });

  it.each<[Pick<JoinReadyInvite, "role" | "inviter">, string]>([
    [{ role: "user", inviter: "maria-k" }, "maria-k invited you as a User."],
    [{ role: "admin", inviter: "Sam.Lee" }, "Sam.Lee invited you as an Admin."],
    [{ role: "user" }, "You were invited as a User."],
    [{ role: "admin" }, "You were invited as an Admin."],
  ])("names the host and states the confirmed invite %o", (facts, sentence) => {
    render(
      <JoinForm
        hash={HASH}
        invite={{ status: "ready", code: CODE, ...facts }}
      />,
    );

    const card = getCard("Join Refact");
    const row = getElement(card.children.item(1), "the inviter row");

    expect(screen.getByText(window.location.host)).toBeInTheDocument();
    expect(row.textContent).toBe(sentence);
    if (facts.inviter === undefined) {
      expect(row.querySelector("svg")).toBeNull();
    } else {
      expect(getElement(row.firstElementChild, "inviter").outerHTML).toBe(
        avatarMarkup(facts.inviter, "sm"),
      );
    }
  });

  it.each<[Pick<JoinReadyInvite, "usesLeft" | "expiresInSeconds">, string]>([
    [{}, STAY],
    [
      { usesLeft: 1, expiresInSeconds: 6 * DAY + 5 * HOUR },
      `This link works once and expires in 6 days. ${STAY}`,
    ],
    [{ usesLeft: 3 }, `This link can be used 3 more times. ${STAY}`],
    [{ expiresInSeconds: DAY }, `This link expires in 1 day. ${STAY}`],
    [
      { expiresInSeconds: 5 * HOUR + 59 * MINUTE },
      `This link expires in 5 hours. ${STAY}`,
    ],
    [{ expiresInSeconds: HOUR }, `This link expires in 1 hour. ${STAY}`],
    [
      { usesLeft: 2, expiresInSeconds: 2 * MINUTE + 30 },
      `This link can be used 2 more times and expires in 2 minutes. ${STAY}`,
    ],
    [
      { expiresInSeconds: 59 },
      `This link expires in less than a minute. ${STAY}`,
    ],
  ])("states only the link facts it was given: %o", (facts, sentence) => {
    render(
      <JoinForm
        hash={HASH}
        invite={{ status: "ready", code: CODE, role: "user", ...facts }}
      />,
    );

    expect(getNote().textContent).toBe(sentence);
  });

  it("does not invent an inviter or link limits that were not supplied", () => {
    render(
      <JoinForm
        hash={HASH}
        invite={{ status: "ready", code: CODE, role: "user" }}
      />,
    );

    expect(document.body.textContent).not.toMatch(
      /maria-k|works once|expires|more times|7 days/,
    );
    expect(document.body.textContent).not.toMatch(/available|taken|welcome/i);
  });

  it("previews the avatar generated from the typed username", async () => {
    const { user } = render(<JoinForm hash={HASH} invite={READY} />);
    const username = getInput("Username");
    const placeholderArt = avatarMarkup("your-name", "xl");
    const typedArt = avatarMarkup("Ada.Lovelace", "xl");

    expect(typedArt).not.toBe(placeholderArt);
    expect(getIdentity().name.textContent).toBe("your-name");
    expect(getIdentity().name).toHaveClass(styles.placeholder);
    expect(getIdentity().avatar.outerHTML).toBe(placeholderArt);

    await user.type(username, "Ada.Lovelace");

    expect(getIdentity().name.textContent).toBe("Ada.Lovelace");
    expect(getIdentity().name).not.toHaveClass(styles.placeholder);
    expect(getIdentity().avatar.outerHTML).toBe(typedArt);

    await user.type(username, "{Backspace}".repeat(9));

    expect(getIdentity().name.textContent).toBe("Ada");
    expect(getIdentity().avatar.outerHTML).toBe(avatarMarkup("Ada", "xl"));

    await user.clear(username);

    expect(getIdentity().name.textContent).toBe("your-name");
    expect(getIdentity().name).toHaveClass(styles.placeholder);
    expect(getIdentity().avatar.outerHTML).toBe(placeholderArt);
  });

  it("reveals the password without submitting and posts natively from the create button", async () => {
    const { user } = render(<JoinForm hash={HASH} invite={READY} />);
    const password = getInput("Password");
    const reveal = screen.getByRole("button", { name: "Show password" });
    const submit = screen.getByRole("button", {
      name: "Create account and sign in",
    });

    expect(reveal).toHaveAttribute("type", "button");
    expect(reveal).toHaveAttribute("aria-controls", password.id);
    expect(reveal).toHaveAttribute("aria-pressed", "false");
    expect(submit).toHaveAttribute("type", "submit");

    await user.type(getInput("Username"), "Ada.Lovelace");
    await user.type(password, PASSWORD);
    await user.click(reveal);

    expect(password).toHaveAttribute("type", "text");
    expect(password).toHaveAttribute("autocomplete", "new-password");
    expect(password.value).toBe(PASSWORD);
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
      ["password", PASSWORD],
    ]);
  });

  it("submits from the keyboard through the create button", async () => {
    const { user } = render(<JoinForm hash={HASH} invite={READY} />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), `${PASSWORD}{Enter}`);

    expect(submissions).toHaveLength(1);
    const [submission] = submissions;
    expect(submission.submitter).toBe(
      screen.getByRole("button", { name: "Create account and sign in" }),
    );
    expect(submission.preventedByForm).toBe(false);
    expect(submission.entries).toEqual([
      ["username", "ada"],
      ["password", PASSWORD],
    ]);
  });

  it("blocks missing fields and submits a short password unchanged", async () => {
    const { user } = render(<JoinForm hash={HASH} invite={READY} />);
    const submit = screen.getByRole("button", {
      name: "Create account and sign in",
    });

    await user.type(getInput("Username"), "Ada-1");
    await user.click(submit);
    expect(submissions).toHaveLength(0);
    await user.clear(getInput("Username"));
    await user.type(getInput("Password"), " é ");
    await user.click(submit);
    expect(submissions).toHaveLength(0);

    await user.type(getInput("Username"), "Ada-1");
    await user.click(submit);
    expect(submissions).toHaveLength(1);
    expect(submissions[0].preventedByForm).toBe(false);
    expect(submissions[0].entries).toEqual([
      ["username", "Ada-1"],
      ["password", " é "],
    ]);
  });

  it.each<[string, RegExp]>([
    ["-x", /Start your username/],
    ["A".repeat(33), /2 to 32/],
    ["Refact", /reserved/],
    ["Ada-01", /chat alias/],
  ])("lets the user correct %s in place", async (name, reason) => {
    const { user } = render(<JoinForm hash={HASH} invite={READY} />);
    const username = getInput("Username");
    await user.type(username, name);
    await user.type(getInput("Password"), "draft{Enter}");

    expect(submissions).toMatchObject([{ preventedByForm: true }]);
    expect(username).toHaveValue(name);
    expect(username).toHaveFocus();
    expect(username).toHaveAttribute("aria-invalid", "true");
    expect(username).toHaveAccessibleDescription(reason);
    expect(screen.getByRole("alert")).toHaveTextContent(reason);
    expect(document.body.textContent).not.toContain("draft");
    expect(document.body.textContent).not.toContain(CODE);

    await user.clear(username);
    await user.type(username, "Ada_01");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(username).not.toHaveAttribute("aria-invalid");
    expect(username).toHaveAccessibleDescription(USERNAME_HELP);
    await user.keyboard("{Enter}");
    expect(submissions).toHaveLength(2);
    expect(submissions[1].preventedByForm).toBe(false);
    expect(submissions[1].entries).toEqual([
      ["username", "Ada_01"],
      ["password", "draft"],
    ]);
  });

  it.each([
    ["/", CODE, `/v1/auth/invite/${CODE}`],
    ["/p/demo-project/", CODE, `/p/demo-project/v1/auth/invite/${CODE}`],
    [
      "/p/demo-project/",
      "v1.abc~def_0",
      "/p/demo-project/v1/auth/invite/v1.abc~def_0",
    ],
    ["/", "...", "/v1/auth/invite/..."],
    ["/p/demo-project/", "..a", "/p/demo-project/v1/auth/invite/..a"],
  ])(
    "posts from %s with code %s to the single-segment endpoint %s",
    (path, code, endpoint) => {
      window.history.pushState(null, "", `${path}#/invite/${code}`);
      render(
        <JoinForm hash={window.location.hash} invite={{ ...READY, code }} />,
      );
      const form = getForm();

      expect(form).toHaveAttribute("action", `v1/auth/invite/${code}`);
      expect(form.action).toBe(`${window.location.origin}${endpoint}`);
    },
  );

  it.each([
    "",
    "#/sign-in",
    `#/reset/${CODE}`,
    `#/chat/../invite/${CODE}`,
    "#/invite/",
    "#/invite/.",
    "#/invite/..",
    "#/invite/K7QM%2F2XPA",
    "#/invite/K7QM%252F2XPA",
    "#/invite/K7QM%2E%2E",
    "#/invite/K7QM/2XPA",
    `#/invite/${CODE}/`,
    `#/invite/${CODE}?next=elsewhere`,
    "#/invite/K7QM 2XPA",
    "#/invite/K7QM\\2XPA",
    '#/invite/K7QM"><b>2XPA',
    "#/invite/K7QMé2XPA",
  ])(
    "never shows, encodes or submits a code from the invalid link %j",
    async (hash) => {
      const { container, user } = render(
        <JoinForm failed hash={hash} invite={READY} />,
      );

      expect(getCard("This invite link is not valid")).toBeInTheDocument();
      expect(
        screen.getByText("Check that you opened the complete link."),
      ).toBeInTheDocument();
      expect(
        screen.getByText(/^Ask an admin\s+for a new link\.$/),
      ).toBeInTheDocument();
      expectNoJoinForm(container);
      expect(document.body.innerHTML).not.toContain("K7QM");
      expect(document.body.innerHTML).not.toContain("2XPA");
      expect(document.body.innerHTML).not.toContain("maria-k");

      await user.click(expectSignInLink());

      expect(submissions).toHaveLength(0);
    },
  );

  it.each<[string, JoinInvite]>([
    ["loading", { status: "loading" }],
    [
      "unavailable with inviter",
      { status: "unavailable", code: CODE, inviter: "maria-k" },
    ],
    ["unavailable", { status: "unavailable", code: CODE }],
  ])(
    "offers no editable form or submit while the invite is %s",
    async (_, invite) => {
      const { container, user } = render(
        <JoinForm failed hash={HASH} invite={invite} />,
      );

      expectNoJoinForm(container);
      expect(document.body.innerHTML).not.toContain(CODE);
      expect(document.body.textContent).not.toContain(FAILURE);

      await user.keyboard("{Enter}");
      await user.click(expectSignInLink());

      expect(submissions).toHaveLength(0);
    },
  );

  it("shows a checking status on the join card while the invite loads", () => {
    render(<JoinForm hash={HASH} invite={{ status: "loading" }} />);

    const card = getCard("Join Refact");

    expect(screen.getByText(window.location.host)).toBeInTheDocument();
    expect(
      within(card).getByRole("status", { name: "Checking your invite link…" }),
    ).toBeInTheDocument();
  });

  it.each([
    ["maria-k", "Ask maria-k for a new link."],
    [undefined, "Ask an admin for a new link."],
  ])(
    "explains an unusable invite from %s without claiming why or when it ended",
    (inviter, sentence) => {
      render(
        <JoinForm
          hash={HASH}
          invite={{ status: "unavailable", code: CODE, inviter }}
        />,
      );

      const card = getCard(UNUSABLE);
      const heading = screen.getByRole("heading", { level: 1 });
      const header = getElement(heading.parentElement, "the header");
      const detail = screen.getByText(UNUSABLE_DETAIL);
      const row = getElement(card.children.item(1), "the inviter row");

      expectChildren(card, [header, row, expectSignInLink()]);
      expectChildren(header, [
        getElement(header.firstElementChild, "the logo"),
        heading,
        detail,
      ]);
      expect(row.textContent).toBe(sentence);
      if (inviter === undefined) {
        expect(row.querySelector("svg")).toBeNull();
      } else {
        expect(getElement(row.firstElementChild, "inviter").outerHTML).toBe(
          avatarMarkup(inviter, "sm"),
        );
      }
      expect(screen.queryByText(window.location.host)).not.toBeInTheDocument();
      expect(document.body.textContent).not.toMatch(
        /\d|seven|days?\b|hours?\b|has expired|more than|older than/i,
      );
    },
  );

  it("shows one generic failure, apart from the field guidance, without echoing credentials", async () => {
    const { rerender, user } = render(<JoinForm hash={HASH} invite={READY} />);

    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    await user.type(getInput("Username"), "ada.lovelace");
    await user.type(getInput("Password"), PASSWORD);
    await user.click(screen.getByRole("button", { name: "Show password" }));
    rerender(<JoinForm failed hash={HASH} invite={READY} />);

    const alerts = screen.getAllByRole("alert");
    expect(alerts).toHaveLength(1);
    expect(alerts[0].textContent).toBe(FAILURE);
    expect(within(getForm()).getByRole("alert")).toBe(alerts[0]);
    expect(getInput("Username")).toHaveAccessibleDescription(USERNAME_HELP);
    expect(getInput("Password")).not.toHaveAccessibleDescription();
    expect(getInput("Username")).not.toHaveAttribute("aria-invalid");
    expect(getInput("Password")).not.toHaveAttribute("aria-invalid");
    expect(document.body.textContent).not.toContain(PASSWORD);
    expect(document.body.textContent).not.toContain(CODE);
    expect(alerts[0].textContent).not.toContain("ada.lovelace");
  });

  it("keeps the password and invite code out of app state and browser storage", async () => {
    window.localStorage.clear();
    window.sessionStorage.clear();
    const { store, user } = render(<JoinForm hash={HASH} invite={READY} />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), PASSWORD);
    await user.click(screen.getByRole("button", { name: "Show password" }));
    await user.click(
      screen.getByRole("button", { name: "Create account and sign in" }),
    );

    expect(submissions).toHaveLength(1);
    const state = JSON.stringify(store.getState());
    expect(state).not.toContain(PASSWORD);
    expect(state).not.toContain(CODE);
    for (const storage of [window.localStorage, window.sessionStorage]) {
      for (let index = 0; index < storage.length; index++) {
        const key = storage.key(index) ?? "";
        expect(`${key}=${storage.getItem(key) ?? ""}`).not.toMatch(
          new RegExp(`${PASSWORD}|${CODE}`),
        );
      }
    }
    expect(window.location.href).not.toContain(PASSWORD);
  });

  it("keeps the draft for the same invite but starts clean for a different invite", async () => {
    const { rerender, user } = render(<JoinForm hash={HASH} invite={READY} />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), PASSWORD);
    await user.click(screen.getByRole("button", { name: "Show password" }));
    rerender(<JoinForm hash={HASH} invite={{ ...READY, usesLeft: 2 }} />);

    expect(getInput("Username").value).toBe("ada");
    expect(getInput("Password").value).toBe(PASSWORD);
    expect(getInput("Password")).toHaveAttribute("type", "text");

    rerender(<JoinForm hash={HASH_B} invite={{ ...READY, code: CODE_B }} />);

    expect(getForm()).toHaveAttribute("action", `v1/auth/invite/${CODE_B}`);
    expect(getInput("Username").value).toBe("");
    expect(getInput("Password").value).toBe("");
    expect(getInput("Password")).toHaveAttribute("type", "password");
    expect(
      screen.getByRole("button", { name: "Show password" }),
    ).toHaveAttribute("aria-pressed", "false");
    expect(getIdentity().name.textContent).toBe("your-name");
    expect(getIdentity().avatar.outerHTML).toBe(
      avatarMarkup("your-name", "xl"),
    );
  });

  it("keeps invite A's facts and form off invite B's link until B's own facts arrive", async () => {
    const { container, rerender, user } = render(
      <JoinForm hash={HASH} invite={READY} />,
    );

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), PASSWORD);
    await user.click(screen.getByRole("button", { name: "Show password" }));
    rerender(<JoinForm failed hash={HASH_B} invite={READY} />);

    expectChecking(container);
    expect(document.body.textContent).not.toMatch(
      /maria-k|invited|\bUser\b|\bAdmin\b|works once|expires|\bada\b/,
    );
    await user.keyboard("{Enter}");
    expect(submissions).toHaveLength(0);

    rerender(<JoinForm hash={HASH_B} invite={READY_B} />);

    const row = getElement(
      getCard("Join Refact").children.item(1),
      "the inviter row",
    );
    expect(row.textContent).toBe("sam.lee invited you as an Admin.");
    expect(getNote().textContent).toBe(
      `This link can be used 3 more times. ${STAY}`,
    );
    expect(document.body.textContent).not.toMatch(
      /maria-k|\bUser\b|works once/,
    );
    expect(getForm()).toHaveAttribute("action", `v1/auth/invite/${CODE_B}`);
    expect(getInput("Username").value).toBe("");
    expect(getInput("Password").value).toBe("");
    expect(getInput("Password")).toHaveAttribute("type", "password");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    await user.type(getInput("Username"), "bea");
    await user.type(getInput("Password"), `${PASSWORD}{Enter}`);

    expect(submissions).toHaveLength(1);
    expect(submissions[0].action).toBe(`v1/auth/invite/${CODE_B}`);
    expect(submissions[0].entries).toEqual([
      ["username", "bea"],
      ["password", PASSWORD],
    ]);
  });

  it("keeps invite A's unavailable notice and inviter off invite B's link", () => {
    const unavailableA: JoinInvite = {
      status: "unavailable",
      code: CODE,
      inviter: "maria-k",
    };
    const { container, rerender } = render(
      <JoinForm hash={HASH} invite={unavailableA} />,
    );

    expect(getCard(UNUSABLE)).toHaveTextContent("Ask maria-k for a new link.");

    rerender(<JoinForm hash={HASH_B} invite={unavailableA} />);

    expectChecking(container);
    expect(document.body.textContent).not.toMatch(
      /maria-k|can't be used|may have|new link/,
    );

    rerender(<JoinForm hash={HASH_B} invite={READY_B} />);

    expect(
      getElement(getCard("Join Refact").children.item(1), "the inviter row")
        .textContent,
    ).toBe("sam.lee invited you as an Admin.");
    expect(getForm()).toHaveAttribute("action", `v1/auth/invite/${CODE_B}`);
    expect(document.body.textContent).not.toMatch(/maria-k|can't be used/);
  });

  it.each<[string, JoinInvite]>([
    ["ready facts for another link", { ...READY, code: CODE_B }],
    [
      "ready facts for a differently cased code",
      { ...READY, code: "k7qm-2xpa" },
    ],
    [
      "ready facts for a percent-encoded code",
      { ...READY, code: "K7QM%2D2XPA" },
    ],
    ["ready facts for a shorter code", { ...READY, code: "K7QM-2XP" }],
    ["ready facts for a padded code", { ...READY, code: ` ${CODE}` }],
    ["ready facts for an empty code", { ...READY, code: "" }],
    [
      "unavailable facts for another link",
      { status: "unavailable", code: CODE_B, inviter: "maria-k" },
    ],
    [
      "unavailable facts for a differently cased code",
      { status: "unavailable", code: "k7qm-2xpa", inviter: "maria-k" },
    ],
  ])("shows only the checking state for %s", async (_, invite) => {
    const { container, user } = render(
      <JoinForm failed hash={HASH} invite={invite} />,
    );

    expectChecking(container);
    expect(document.body.textContent).not.toMatch(
      /maria-k|invited|\bUser\b|works once|expires|can't be used/,
    );

    await user.keyboard("{Enter}");

    expect(submissions).toHaveLength(0);
  });

  it("does not keep typed credentials across remounts", async () => {
    const { unmount, user } = render(<JoinForm hash={HASH} invite={READY} />);

    await user.type(getInput("Username"), "ada");
    await user.type(getInput("Password"), PASSWORD);
    unmount();
    render(<JoinForm hash={HASH} invite={READY} />);

    expect(getInput("Username").value).toBe("");
    expect(getInput("Password").value).toBe("");
    expect(getIdentity().name.textContent).toBe("your-name");
  });

  it("arranges the join card like the approved mockup", () => {
    render(<JoinForm failed hash={HASH} invite={READY} />);

    const main = screen.getByRole("main");
    const heading = screen.getByRole("heading", {
      level: 1,
      name: "Join Refact",
    });
    const header = getElement(heading.parentElement, "the header");
    const card = getCard("Join Refact");
    const logo = getElement(header.firstElementChild, "the logo");
    const row = getElement(card.children.item(1), "the inviter row");
    const form = getForm();
    const { identity, text, avatar, name } = getIdentity();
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
    const submit = within(form).getByRole("button", {
      name: "Create account and sign in",
    });
    const note = getNote();

    expectChildren(main, [card]);
    expectChildren(card, [header, row, form, note]);
    expectChildren(header, [
      logo,
      heading,
      screen.getByText(window.location.host),
    ]);
    expectChildren(form, [
      identity,
      usernameField,
      passwordField,
      alert,
      submit,
    ]);
    expectChildren(identity, [avatar, text]);
    expectChildren(text, [
      name,
      screen.getByText("Your avatar is generated from your username."),
    ]);
    expectChildren(usernameField, [
      screen.getByText("Username"),
      username,
      screen.getByText(USERNAME_HELP),
    ]);
    expectChildren(passwordField, [
      screen.getByText("Password"),
      passwordControl,
    ]);
    expectChildren(passwordControl, [password, reveal]);

    expect(logo).toHaveAttribute("aria-hidden", "true");
    expect(logo.querySelector("svg")).not.toBeNull();
    expect(avatar).toHaveAttribute("aria-hidden", "true");
    expect(note.firstElementChild?.tagName.toLowerCase()).toBe("svg");
    const icons = Array.from(main.querySelectorAll("svg"));
    expect(icons).toHaveLength(6);
    for (const icon of icons) {
      expect(icon.closest('[aria-hidden="true"]')).not.toBeNull();
    }
  });
});
