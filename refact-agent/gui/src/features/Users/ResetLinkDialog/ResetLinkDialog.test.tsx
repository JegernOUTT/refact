import type { act as DomAct } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  act as rtlAct,
  render,
  screen,
  within,
} from "../../../utils/test-utils";
import type { UsersViewer } from "../UsersPanel";
import { ResetLinkDialog } from "./ResetLinkDialog";
import type {
  ConfirmedResetLink,
  ResetLinkAccount,
  ResetLinkDialogProps,
  ResetLinkState,
} from "./ResetLinkDialog";

type CopyCallback = (text: string) => Promise<void>;

const act = rtlAct as typeof DomAct;
const ORIGIN = window.location.origin;
const CODE = "r7Kq2mXv9pLt-0_aB3cD4eF5";
const OTHER_CODE = "Zk4-w0Lp_8rNe2Qy~v1.x";
const BOB_CODE = "b0b-Reset_9xQ2mT7kLp";
const NORTH_CODE = "n0rth-Reset_4hW8cJ1sDz";
const URL_A = `${ORIGIN}/p/atlas/#/reset/${CODE}`;

const ALICE: ResetLinkAccount = { id: "acc_alice", username: "alice" };
const BOB: ResetLinkAccount = { id: "acc_bob", username: "bob" };

const ADMIN: UsersViewer = {
  kind: "account",
  accountId: "acc_root",
  role: "admin",
};
const OWNER: UsersViewer = { kind: "owner", accountId: null };
const OTHER_ADMIN: UsersViewer = {
  kind: "account",
  accountId: "acc_carol",
  role: "admin",
};
const MEMBER: UsersViewer = {
  kind: "account",
  accountId: "acc_dave",
  role: "user",
};

const LINK_A: ConfirmedResetLink = {
  openingSequence: 1,
  viewer: ADMIN,
  projectId: "atlas",
  accountId: ALICE.id,
  url: URL_A,
};

const FRESH_LINK: ConfirmedResetLink = {
  ...LINK_A,
  openingSequence: 2,
  url: `${ORIGIN}/p/atlas/#/reset/${OTHER_CODE}`,
};

const ready = (link: ConfirmedResetLink): ResetLinkState => ({
  status: "ready",
  link,
});

const REFUSED =
  "This reset link can’t be shown. Close this and create a new one.";
const CREATE_FAILED =
  "Couldn’t create the reset link. Close this and try again.";
const COPIED = "Reset link copied.";
const COPY_FAILED =
  "Couldn’t copy the reset link. Select it and copy it manually.";
const DENIED = "Only the owner or an admin can create password reset links.";

const LEAK_MARKER = "leak-marker-5c19e2";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: unknown) => void = () => undefined;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

type Inputs = Omit<ResetLinkDialogProps, "onClose">;

function setup(overrides: Partial<Inputs> = {}) {
  const copy = vi.fn<CopyCallback>(() => Promise.resolve());
  let inputs: Inputs = {
    open: true,
    openingSequence: 1,
    viewer: ADMIN,
    projectId: "atlas",
    account: ALICE,
    link: ready(LINK_A),
    copyText: copy,
    ...overrides,
  };
  const onClose = vi.fn<() => void>();
  const dialog = () => <ResetLinkDialog {...inputs} onClose={onClose} />;
  const view = render(dialog());
  const update = (next: Partial<Inputs>) => {
    inputs = { ...inputs, ...next };
    view.rerender(dialog());
  };
  return { user: view.user, copy, onClose, update };
}

const linkBox = () => screen.queryByRole("textbox", { name: "Reset link" });
const copyButton = () => screen.getByRole("button", { name: "Copy link" });
const queryCopyButton = () =>
  screen.queryByRole("button", { name: "Copy link" });
const dialog = () => screen.getByRole("dialog");

function expectNoLink(...codes: string[]) {
  expect(linkBox()).toBeNull();
  expect(queryCopyButton()).toBeNull();
  for (const code of [CODE, ...codes]) {
    expect(document.body.innerHTML).not.toContain(code);
  }
}

function expectRefused(...codes: string[]) {
  expect(within(dialog()).getByRole("alert")).toHaveTextContent(REFUSED);
  expectNoLink(...codes);
  expect(screen.queryByRole("button", { name: "Done" })).toBeNull();
  expect(screen.getByRole("button", { name: "Close" })).toBeInTheDocument();
}

function expectNoNotices() {
  expect(within(dialog()).queryByRole("status")).toBeNull();
  expect(within(dialog()).queryByRole("alert")).toBeNull();
}

function serialize(value: unknown): string {
  if (value instanceof Error) return `${value.message}\n${value.stack ?? ""}`;
  if (typeof value === "string") return value;
  try {
    return String(JSON.stringify(value));
  } catch {
    return String(value);
  }
}

async function finish(run: () => void, promise: Promise<unknown>) {
  await act(async () => {
    run();
    await promise.catch(() => undefined);
  });
}

describe("ResetLinkDialog", () => {
  const initialHref = window.location.href;
  afterEach(() => {
    vi.restoreAllMocks();
    window.history.replaceState(null, "", initialHref);
  });

  it("allows a root link only when confirmed for an explicit current root opening", async () => {
    window.history.replaceState(null, "", "/");
    const url = `${ORIGIN}/#/reset/${CODE}`;
    const rootLink = { ...LINK_A, url, mount: "/" };
    const { update, copy, user } = setup({ mount: "/", link: ready(rootLink) });
    expect(linkBox()).toHaveValue(url);
    await user.click(copyButton());
    expect(copy).toHaveBeenCalledExactlyOnceWith(url);
    update({ link: ready({ ...LINK_A, url }) });
    expectRefused();
    update({ link: ready({ ...rootLink, url: URL_A }) });
    expectRefused();
    window.history.replaceState(null, "", "/p/atlas/");
    update({ link: ready(rootLink) });
    expectRefused();
  });

  it("retires the previous opening across mount changes even for the same project", () => {
    window.history.replaceState(null, "", "/");
    const rootLink = {
      ...LINK_A,
      url: `${ORIGIN}/#/reset/${CODE}`,
      mount: "/",
    };
    const { update } = setup({ mount: "/", link: ready(rootLink) });
    expect(linkBox()).toHaveValue(rootLink.url);
    window.history.replaceState(null, "", "/p/atlas/");
    const project = { ...LINK_A, mount: "/p/atlas/" };
    update({ mount: project.mount, link: ready(project) });
    expectRefused();
    update({
      openingSequence: 2,
      link: ready({ ...project, openingSequence: 2 }),
    });
    expect(linkBox()).toHaveValue(URL_A);
    window.history.replaceState(null, "", "/");
    update({ mount: "/", link: ready({ ...rootLink, openingSequence: 2 }) });
    expectRefused();
  });

  it("refuses an implicit root, untrusted paths, or a mismatched explicit project mount", () => {
    window.history.replaceState(null, "", "/");
    const { update } = setup({
      link: ready({ ...LINK_A, url: `${ORIGIN}/#/reset/${CODE}` }),
    });
    expectRefused();
    for (const [index, mount] of ["/p/other/", "/unexpected/"].entries()) {
      window.history.replaceState(null, "", mount);
      const openingSequence = index + 2;
      update({
        mount,
        openingSequence,
        link: ready({
          ...LINK_A,
          mount,
          openingSequence,
          url: `${ORIGIN}${mount}#/reset/${CODE}`,
        }),
      });
      expectRefused();
    }
  });

  it.each([
    ["owner", OWNER],
    ["admin", ADMIN],
  ] as const)(
    "shows the %s the server-confirmed link for the selected account in a read-only field",
    (_label, viewer) => {
      const fetchSpy = vi.spyOn(globalThis, "fetch");
      const { copy } = setup({ viewer, link: ready({ ...LINK_A, viewer }) });

      const shown = screen.getByRole("dialog", {
        name: "Password reset link for alice",
      });
      expect(shown).toHaveAccessibleDescription(
        "Opening it lets alice choose a new password. Once it’s saved, their other sessions are signed out.",
      );
      expect(shown).toHaveTextContent("It works once.");
      expect(shown).not.toHaveTextContent("It expires");
      expect(shown.querySelector("time")).toBeNull();
      const field = linkBox();
      expect(field).toHaveValue(URL_A);
      expect(field).toHaveAttribute("readonly");
      expect(field).toHaveAttribute("type", "text");
      expect(field?.tagName).toBe("INPUT");
      expect(copyButton()).toBeEnabled();
      expect(screen.getByRole("button", { name: "Done" })).toBeEnabled();
      expectNoNotices();
      expect(copy).not.toHaveBeenCalled();
      expect(fetchSpy).not.toHaveBeenCalled();
    },
  );

  it("states the expiry only when the server supplies one", () => {
    const expiresAt = Date.UTC(2031, 2, 4, 15, 30);
    const { update } = setup({ link: ready({ ...LINK_A, expiresAt }) });

    const time = dialog().querySelector("time");
    expect(time).toHaveAttribute("dateTime", "2031-03-04T15:30:00.000Z");
    expect(time?.textContent).not.toBe("");
    expect(dialog()).toHaveTextContent(
      `It works once. It expires ${time?.textContent ?? ""}.`,
    );
    expect(linkBox()).toHaveValue(URL_A);

    update({ link: ready(LINK_A) });

    expect(dialog().querySelector("time")).toBeNull();
    expect(dialog()).not.toHaveTextContent("It expires");
  });

  it.each([
    ["not a number", Number.NaN],
    ["infinite", Number.POSITIVE_INFINITY],
    ["outside the date range", 8.64e15 + 1],
  ])("refuses a link whose expiry is %s", (_label, expiresAt) => {
    setup({ link: ready({ ...LINK_A, expiresAt }) });

    expectRefused();
  });

  it("accepts codes with every URL-unreserved character", () => {
    const url = `${ORIGIN}/p/atlas/#/reset/${OTHER_CODE}`;
    setup({ link: ready({ ...LINK_A, url }) });

    expect(linkBox()).toHaveValue(url);
  });

  it("finds the project by its encoded path segment", () => {
    const url = `${ORIGIN}/p/team%20one/#/reset/${CODE}`;
    setup({
      projectId: "team one",
      link: ready({ ...LINK_A, projectId: "team one", url }),
    });

    expect(linkBox()).toHaveValue(url);
  });

  const host = window.location.host;
  const otherScheme = ORIGIN.startsWith("https:")
    ? ORIGIN.replace(/^https:/u, "http:")
    : ORIGIN.replace(/^http:/u, "https:");

  it.each([
    ["another origin", `https://refact.example/p/atlas/#/reset/${CODE}`],
    ["another scheme", `${otherScheme}/p/atlas/#/reset/${CODE}`],
    [
      "another port",
      `http://${window.location.hostname}:1/p/atlas/#/reset/${CODE}`,
    ],
    ["embedded credentials", `http://admin:pw@${host}/p/atlas/#/reset/${CODE}`],
    ["another project", `${ORIGIN}/p/borealis/#/reset/${CODE}`],
    ["a project prefix", `${ORIGIN}/p/atlas2/#/reset/${CODE}`],
    ["no project", `${ORIGIN}/#/reset/${CODE}`],
    ["a missing trailing slash", `${ORIGIN}/p/atlas#/reset/${CODE}`],
    ["a deeper path", `${ORIGIN}/p/atlas/users/#/reset/${CODE}`],
    ["a query", `${ORIGIN}/p/atlas/?next=1#/reset/${CODE}`],
    ["an invite route", `${ORIGIN}/p/atlas/#/invite/${CODE}`],
    ["a sign-in route", `${ORIGIN}/p/atlas/#/sign-in`],
    ["no route", `${ORIGIN}/p/atlas/`],
    ["an empty code", `${ORIGIN}/p/atlas/#/reset/`],
    ["an escaped separator", `${ORIGIN}/p/atlas/#/reset/${CODE}%2Fx`],
    ["an extra segment", `${ORIGIN}/p/atlas/#/reset/${CODE}/x`],
    ["a dot segment", `${ORIGIN}/p/atlas/#/reset/..`],
    ["surrounding whitespace", ` ${URL_A} `],
    ["an upper-case scheme", URL_A.replace(/^http/u, "HTTP")],
    ["a relative path", `/p/atlas/#/reset/${CODE}`],
    ["a hash only", `#/reset/${CODE}`],
    ["a script URL", `javascript:void(0)//#/reset/${CODE}`],
    ["a data URL", `data:text/html,#/reset/${CODE}`],
    ["text", `reset ${CODE}`],
    ["an empty string", ""],
  ])("refuses a URL with %s", (_label, url) => {
    const { copy } = setup({ link: ready({ ...LINK_A, url }) });

    expectRefused();
    expect(copy).not.toHaveBeenCalled();
  });

  it("refuses links when the page itself has an opaque origin", () => {
    const page = window.location.href;
    const { happyDOM } = window as unknown as {
      happyDOM: { setURL: (url: string) => void };
    };
    happyDOM.setURL("file:///p/atlas/");
    try {
      expect(window.location.origin).toBe("null");
      setup({
        link: ready({ ...LINK_A, url: `file:///p/atlas/#/reset/${CODE}` }),
      });

      expectRefused();
    } finally {
      happyDOM.setURL(page);
    }
  });

  it.each([
    ["another account", { accountId: BOB.id }],
    ["another project", { projectId: "borealis" }],
  ])("refuses a link issued for %s", (_label, override) => {
    setup({ link: ready({ ...LINK_A, ...override }) });

    expectRefused();
  });

  it("refuses every link when no project is selected", () => {
    setup({
      projectId: "",
      link: ready({
        ...LINK_A,
        projectId: "",
        url: `${ORIGIN}/p//#/reset/${CODE}`,
      }),
    });

    expectRefused();
  });

  it.each([
    ["another admin", OTHER_ADMIN],
    ["another role", { ...ADMIN, role: "user" }],
    ["another viewer kind", { kind: "owner", accountId: ADMIN.accountId }],
    ["a missing viewer", undefined as unknown as UsersViewer],
  ] as const)("refuses a confirmation issued to %s", (_label, viewer) => {
    setup({ link: ready({ ...LINK_A, viewer }) });

    expectRefused();
  });

  it.each([0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1])(
    "refuses an invalid opening sequence %s even when confirmed",
    (openingSequence) => {
      setup({ openingSequence, link: ready({ ...LINK_A, openingSequence }) });

      expectRefused();
    },
  );

  it("preserves the link and copy result across equivalent rerenders", async () => {
    const { user, update } = setup();
    await user.click(copyButton());
    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );

    update({
      account: { ...ALICE },
      viewer: { ...ADMIN },
      link: ready({ ...LINK_A, viewer: { ...ADMIN } }),
    });

    expect(linkBox()).toHaveValue(URL_A);
    expect(copyButton()).toBeEnabled();
    expect(within(dialog()).getByRole("status")).toHaveTextContent(COPIED);
  });

  it("refuses late confirmations and cannot roll back to a retired opening", () => {
    const { update } = setup({ link: { status: "pending" } });

    update({ open: false });
    update({ open: true, openingSequence: 2 });
    update({ link: ready(LINK_A) });
    expectRefused();

    update({ link: ready(FRESH_LINK) });
    expect(linkBox()).toHaveValue(FRESH_LINK.url);
    expect(copyButton()).toBeEnabled();

    update({ openingSequence: 1, link: ready({ ...LINK_A }) });
    expectRefused(OTHER_CODE);
  });

  it("clears copy feedback when the same URL is confirmed for a new opening", async () => {
    const { user, update } = setup();
    await user.click(copyButton());
    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );

    update({ openingSequence: 2 });
    expectRefused();
    update({ link: ready({ ...LINK_A, openingSequence: 2 }) });

    expect(linkBox()).toHaveValue(URL_A);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
  });

  it("shows progress while the link is being created and a generic failure", () => {
    const { update } = setup({ link: { status: "pending" } });

    expect(within(dialog()).getByRole("status")).toHaveTextContent(
      "Creating the reset link…",
    );
    expect(within(dialog()).queryByRole("alert")).toBeNull();
    expectNoLink();
    expect(screen.getByRole("button", { name: "Close" })).toBeEnabled();

    update({ link: { status: "failed" } });

    expect(within(dialog()).getByRole("alert")).toHaveTextContent(
      CREATE_FAILED,
    );
    expect(within(dialog()).queryByRole("status")).toBeNull();
    expectNoLink();

    update({ link: ready(LINK_A) });

    expectNoNotices();
    expect(linkBox()).toHaveValue(URL_A);
  });

  it.each([
    ["a member", MEMBER],
    ["a signed-out visitor", { kind: "unauthenticated" } as UsersViewer],
    [
      "an unknown role",
      {
        kind: "account",
        accountId: "acc_eve",
        role: "Admin",
      } as unknown as UsersViewer,
    ],
    [
      "an unknown kind",
      { kind: "Owner", accountId: null } as unknown as UsersViewer,
    ],
  ])("never shows a supplied link to %s", (_label, viewer) => {
    const { copy } = setup({ viewer, link: ready({ ...LINK_A, viewer }) });

    const denied = screen.getByRole("dialog", { name: "Password reset link" });
    expect(denied).toHaveAccessibleDescription(DENIED);
    expect(denied).not.toHaveTextContent("alice");
    expectNoLink();
    expect(screen.getByRole("button", { name: "Close" })).toBeEnabled();
    expect(copy).not.toHaveBeenCalled();
  });

  it("reports a copy only after the adapter fulfils, without touching the clipboard itself", async () => {
    const writeText = vi.spyOn(navigator.clipboard, "writeText");
    const pending = deferred<undefined>();
    const { user, copy, update } = setup();
    copy.mockImplementation(() => pending.promise);

    await user.click(copyButton());

    expect(copy).toHaveBeenCalledTimes(1);
    expect(copy).toHaveBeenCalledWith(URL_A);
    expect(copyButton()).toBeDisabled();
    expectNoNotices();

    update({ link: ready({ ...LINK_A }) });
    expect(copyButton()).toBeDisabled();
    expectNoNotices();

    pending.resolve(undefined);

    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );
    expect(within(dialog()).queryByRole("alert")).toBeNull();
    expect(copyButton()).toBeEnabled();
    expect(writeText).not.toHaveBeenCalled();
  });

  it.each([
    [
      "rejects",
      (url: string) =>
        Promise.reject(new Error(`clipboard refused ${url} ${LEAK_MARKER}`)),
    ],
    [
      "rejects with a non-error",
      (url: string) => Promise.reject({ detail: `${url} ${LEAK_MARKER}` }),
    ],
    [
      "throws",
      (url: string): Promise<void> => {
        throw new Error(`clipboard refused ${url} ${LEAK_MARKER}`);
      },
    ],
  ])(
    "shows a generic failure when the adapter %s and copies again on retry",
    async (_label, failure) => {
      const consoleSpies = (
        ["debug", "error", "info", "log", "warn"] as const
      ).map((method) => vi.spyOn(console, method));
      const { user, copy } = setup();
      copy.mockImplementationOnce(failure);

      await user.click(copyButton());

      expect(await within(dialog()).findByRole("alert")).toHaveTextContent(
        COPY_FAILED,
      );
      expect(within(dialog()).queryByRole("status")).toBeNull();
      expect(document.body.innerHTML).not.toContain(LEAK_MARKER);
      expect(document.body.innerHTML).not.toContain("clipboard refused");
      expect(linkBox()).toHaveValue(URL_A);
      expect(copyButton()).toBeEnabled();

      await user.click(copyButton());

      expect(await within(dialog()).findByRole("status")).toHaveTextContent(
        COPIED,
      );
      expect(within(dialog()).queryByRole("alert")).toBeNull();
      expect(copy).toHaveBeenCalledTimes(2);
      expect(copy).toHaveBeenNthCalledWith(2, URL_A);
      const logged = consoleSpies
        .flatMap((spy) => spy.mock.calls.flat().map(serialize))
        .join("\n");
      expect(logged).not.toContain(LEAK_MARKER);
      expect(logged).not.toContain(CODE);
    },
  );

  it("offers manual copying when copying is off", async () => {
    const { user, update, copy } = setup({ copyText: null });

    expect(linkBox()).toHaveValue(URL_A);
    expect(queryCopyButton()).toBeNull();
    expect(dialog()).toHaveTextContent(
      "Copying is off here. Select the link and copy it manually.",
    );
    expectNoNotices();

    update({ copyText: copy });
    await user.click(copyButton());

    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );
    expect(dialog()).not.toHaveTextContent("Copying is off here.");
  });

  it("drops a stale link and a late copy when the account changes", async () => {
    const pending = deferred<undefined>();
    const { user, copy, update } = setup();
    copy.mockImplementationOnce(() => pending.promise);

    await user.click(copyButton());
    update({ account: BOB });

    expect(
      screen.getByRole("dialog", { name: "Password reset link for bob" }),
    ).toBeInTheDocument();
    expectRefused();

    await finish(() => pending.resolve(undefined), pending.promise);

    expectRefused();
    expect(within(dialog()).queryByRole("status")).toBeNull();

    const bobUrl = `${ORIGIN}/p/atlas/#/reset/${BOB_CODE}`;
    update({
      openingSequence: 2,
      link: ready({ ...FRESH_LINK, accountId: BOB.id, url: bobUrl }),
    });

    expect(linkBox()).toHaveValue(bobUrl);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
    expect(document.body.innerHTML).not.toContain(CODE);

    update({ account: ALICE });

    expectRefused(BOB_CODE);
  });

  it.each([
    ["account", { account: BOB }, { account: ALICE }],
    ["project", { projectId: "borealis" }, { projectId: "atlas" }],
    ["admin", { viewer: OTHER_ADMIN }, { viewer: ADMIN }],
    [
      "viewer kind",
      { viewer: { kind: "owner", accountId: ADMIN.accountId } },
      { viewer: ADMIN },
    ],
  ] as const)(
    "does not restore a link or copy result after switching %s and back",
    async (_label, away, back) => {
      const { user, copy, update } = setup();

      await user.click(copyButton());
      expect(await within(dialog()).findByRole("status")).toHaveTextContent(
        COPIED,
      );

      update(away);
      expectRefused();
      update(back);
      expectRefused();

      update({ link: { status: "pending" } });
      expectNoLink();
      update({ link: ready({ ...LINK_A }) });
      expectRefused();
      update({ openingSequence: 2 });
      expectRefused();
      update({ link: ready({ ...LINK_A, openingSequence: 2 }) });
      expect(linkBox()).toHaveValue(URL_A);
      expect(copyButton()).toBeEnabled();
      expectNoNotices();

      update({ link: ready(FRESH_LINK) });

      expect(linkBox()).toHaveValue(FRESH_LINK.url);
      expect(copyButton()).toBeEnabled();
      expectNoNotices();
      await user.click(copyButton());
      expect(copy).toHaveBeenNthCalledWith(2, FRESH_LINK.url);
    },
  );

  it("drops a stale link and a late copy failure when the project changes", async () => {
    const pending = deferred<undefined>();
    const { user, copy, update } = setup();
    copy.mockImplementationOnce(() => pending.promise);

    await user.click(copyButton());
    update({ projectId: "borealis" });

    expectRefused();

    await finish(
      () => pending.reject(new Error(`late ${LEAK_MARKER}`)),
      pending.promise,
    );

    expectRefused();
    expect(document.body.innerHTML).not.toContain(LEAK_MARKER);

    const northUrl = `${ORIGIN}/p/borealis/#/reset/${NORTH_CODE}`;
    update({
      openingSequence: 2,
      link: ready({
        ...FRESH_LINK,
        projectId: "borealis",
        accountId: ALICE.id,
        url: northUrl,
      }),
    });

    expect(linkBox()).toHaveValue(northUrl);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
  });

  it("does not restore a link when the same viewer regains permission", () => {
    const { update } = setup();
    expect(linkBox()).toHaveValue(URL_A);

    update({ viewer: { ...ADMIN, role: "user" } });
    expectNoLink();
    expect(dialog()).toHaveAccessibleDescription(DENIED);

    update({ viewer: ADMIN });
    expectRefused();

    update({ openingSequence: 2, link: ready(FRESH_LINK) });
    expect(linkBox()).toHaveValue(FRESH_LINK.url);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
  });

  it.each([
    ["the same", URL_A],
    ["a different", FRESH_LINK.url],
  ])("forgets copy results on viewer change: %s URL", async (_label, url) => {
    const pending = deferred<undefined>();
    const { user, copy, update } = setup();

    await user.click(copyButton());
    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );

    update({ viewer: OTHER_ADMIN });

    expectRefused();
    update({
      openingSequence: 2,
      link: ready({ ...FRESH_LINK, viewer: OTHER_ADMIN, url }),
    });
    expect(linkBox()).toHaveValue(url);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();

    copy.mockImplementationOnce(() => pending.promise);
    await user.click(copyButton());
    update({ viewer: MEMBER });

    expectNoLink(OTHER_CODE);
    expect(dialog()).toHaveAccessibleDescription(DENIED);

    await finish(() => pending.resolve(undefined), pending.promise);
    update({ viewer: OWNER });

    expectRefused(OTHER_CODE);
    update({
      openingSequence: 3,
      link: ready({ ...LINK_A, openingSequence: 3, viewer: OWNER }),
    });
    expect(linkBox()).toHaveValue(URL_A);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
  });

  it("does not restore a copy result when the original link returns", async () => {
    const { user, update } = setup();

    await user.click(copyButton());
    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      COPIED,
    );

    const nextUrl = `${ORIGIN}/p/atlas/#/reset/${OTHER_CODE}`;
    update({ link: ready({ ...LINK_A, url: nextUrl }) });

    expect(linkBox()).toHaveValue(nextUrl);
    expectNoNotices();
    expect(document.body.innerHTML).not.toContain(CODE);

    update({ link: ready(LINK_A) });

    expect(linkBox()).toHaveValue(URL_A);
    expect(copyButton()).toBeEnabled();
    expectNoNotices();
  });

  it.each([
    ["pending", { status: "pending" }],
    ["failed", { status: "failed" }],
    ["invalid", ready({ ...LINK_A, expiresAt: Number.NaN })],
  ] as const)(
    "clears copy errors when the link becomes %s",
    async (_label, link) => {
      const { user, copy, update } = setup();
      copy.mockRejectedValueOnce(new Error("refused"));
      await user.click(copyButton());
      expect(await within(dialog()).findByRole("alert")).toHaveTextContent(
        COPY_FAILED,
      );

      update({ link });
      expectNoLink();
      update({ link: ready(LINK_A) });

      expect(linkBox()).toHaveValue(URL_A);
      expect(copyButton()).toBeEnabled();
      expectNoNotices();
    },
  );

  it.each([
    ["fulfills", "link replacement"],
    ["rejects", "link replacement"],
    ["fulfills", "viewer change"],
    ["rejects", "viewer change"],
  ] as const)(
    "ignores an earlier copy that %s during a new copy of the same URL after a %s",
    async (outcome, change) => {
      const previous = deferred<undefined>();
      const latest = deferred<undefined>();
      const { user, copy, update } = setup();
      copy
        .mockReturnValueOnce(previous.promise)
        .mockReturnValueOnce(latest.promise);

      await user.click(copyButton());
      expect(copyButton()).toBeDisabled();
      if (change === "viewer change") {
        update({ viewer: OTHER_ADMIN });
        expectRefused();
        update({
          openingSequence: 2,
          link: ready({ ...LINK_A, viewer: OTHER_ADMIN, openingSequence: 2 }),
        });
      } else {
        update({ link: ready({ ...LINK_A, url: FRESH_LINK.url }) });
        expect(linkBox()).toHaveValue(FRESH_LINK.url);
        expect(copyButton()).toBeEnabled();
        update({ link: ready(LINK_A) });
      }
      expect(linkBox()).toHaveValue(URL_A);
      expect(copyButton()).toBeEnabled();
      expectNoNotices();
      await user.click(copyButton());
      expect(copy).toHaveBeenNthCalledWith(1, URL_A);
      expect(copy).toHaveBeenNthCalledWith(2, URL_A);
      expect(copyButton()).toBeDisabled();

      await finish(() => {
        if (outcome === "fulfills") previous.resolve(undefined);
        else previous.reject(new Error("stale failure"));
      }, previous.promise);
      expect(copyButton()).toBeDisabled();
      expectNoNotices();

      if (outcome === "fulfills") {
        await finish(() => latest.reject(new Error("refused")), latest.promise);
        expect(within(dialog()).getByRole("alert")).toHaveTextContent(
          COPY_FAILED,
        );
        expect(within(dialog()).queryByRole("status")).toBeNull();
        expect(copyButton()).toBeEnabled();
        await user.click(copyButton());
        expect(copy).toHaveBeenNthCalledWith(3, URL_A);
      } else {
        await finish(() => latest.resolve(undefined), latest.promise);
      }
      expect(await within(dialog()).findByRole("status")).toHaveTextContent(
        COPIED,
      );
      expect(within(dialog()).queryByRole("alert")).toBeNull();
      expect(copyButton()).toBeEnabled();
    },
  );

  it("ignores the previous link's copy finishing after the replacement's copy starts", async () => {
    const first = deferred<undefined>();
    const second = deferred<undefined>();
    const { user, copy, update } = setup();
    copy
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);

    await user.click(copyButton());
    const nextUrl = `${ORIGIN}/p/atlas/#/reset/${OTHER_CODE}`;
    update({ link: ready({ ...LINK_A, url: nextUrl }) });
    expect(copyButton()).toBeEnabled();
    await user.click(copyButton());

    await finish(() => first.resolve(undefined), first.promise);

    expect(copyButton()).toBeDisabled();
    expectNoNotices();

    second.reject(new Error("refused"));

    expect(await within(dialog()).findByRole("alert")).toHaveTextContent(
      COPY_FAILED,
    );
    expect(copy).toHaveBeenNthCalledWith(1, URL_A);
    expect(copy).toHaveBeenNthCalledWith(2, nextUrl);
  });

  it.each(["Done", "Escape"] as const)(
    "closes with %s and refuses the previous opening’s link and copy result",
    async (how) => {
      const late = deferred<undefined>();
      const { user, copy, onClose, update } = setup();

      await user.click(copyButton());
      expect(await within(dialog()).findByRole("status")).toHaveTextContent(
        COPIED,
      );
      copy.mockImplementationOnce(() => late.promise);
      await user.click(copyButton());

      if (how === "Done") {
        await user.click(screen.getByRole("button", { name: "Done" }));
      } else {
        await user.keyboard("{Escape}");
      }

      expect(onClose).toHaveBeenCalledTimes(1);
      update({ open: false });

      expect(screen.queryByRole("dialog")).toBeNull();
      expect(document.body.innerHTML).not.toContain(CODE);

      await finish(() => late.resolve(undefined), late.promise);
      update({ open: true });

      expectRefused();
      update({
        openingSequence: 2,
        link: ready({ ...LINK_A, openingSequence: 2 }),
      });
      expect(linkBox()).toHaveValue(URL_A);
      expect(copyButton()).toBeEnabled();
      expectNoNotices();
      await user.click(copyButton());
      expect(copy).toHaveBeenNthCalledWith(3, URL_A);
    },
  );

  it("keeps the link out of logs, storage, the address bar and the network", async () => {
    const consoleSpies = (
      ["debug", "error", "info", "log", "warn"] as const
    ).map((method) => vi.spyOn(console, method));
    const localWrites = vi.spyOn(window.localStorage, "setItem");
    const sessionWrites = vi.spyOn(window.sessionStorage, "setItem");
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const address = window.location.href;
    const { user, copy, update } = setup({
      link: ready({ ...LINK_A, expiresAt: Date.UTC(2031, 0, 1) }),
    });
    copy.mockImplementationOnce(() =>
      Promise.reject(new Error(`${URL_A} ${LEAK_MARKER}`)),
    );

    await user.click(copyButton());
    await within(dialog()).findByRole("alert");
    await user.click(copyButton());
    await within(dialog()).findByRole("status");
    update({ account: BOB });
    update({ open: false });

    const logged = consoleSpies
      .flatMap((spy) => spy.mock.calls.flat().map(serialize))
      .join("\n");
    const writes = [...localWrites.mock.calls, ...sessionWrites.mock.calls]
      .flat()
      .join("\n");
    const stored = [window.localStorage, window.sessionStorage]
      .flatMap((storage) =>
        Array.from({ length: storage.length }, (_, index) => {
          const key = storage.key(index) ?? "";
          return `${key}=${storage.getItem(key) ?? ""}`;
        }),
      )
      .join("\n");
    for (const secret of [CODE, LEAK_MARKER]) {
      expect(logged).not.toContain(secret);
      expect(writes).not.toContain(secret);
      expect(stored).not.toContain(secret);
      expect(document.cookie).not.toContain(secret);
      expect(document.body.innerHTML).not.toContain(secret);
    }
    expect(window.location.href).toBe(address);
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});
