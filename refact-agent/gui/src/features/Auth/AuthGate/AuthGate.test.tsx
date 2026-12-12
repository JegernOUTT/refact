import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { StrictMode, useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AuthGate } from "./AuthGate";
import type {
  InviteLinkStatus,
  LinkStatusLoader,
  ResetLinkStatus,
} from "./AuthGate";

type WhoamiCall = {
  input: RequestInfo | URL;
  init: RequestInit | undefined;
  reply: (response: Response) => void;
  fail: (reason: unknown) => void;
};

type LoaderCall<T> = {
  code: string;
  signal: AbortSignal;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
};

const CODE = "K7QM-2XPA";
const CODE_B = "Q3ZT-8LNC";
const TOKEN = "s3cr3t-Link-T0ken";
const WORKSPACE = "Workspace content";
const OPENING = "Opening Refact…";
const SIGN_IN = "Sign in to Refact";
const SESSION_FAILED = "Couldn't check your sign-in";
const INVITE_FAILED = "Couldn't check your invite link";
const RESET_FAILED = "Couldn't check your reset link";
const CHECKING_INVITE = "Checking your invite link…";
const CHECKING_RESET = "Checking your reset link…";
const JOIN_FORM = "Join Refact";
const TEN_MINUTES = 10 * 60 * 1000;
const RESET_FORM = "Choose a new password";

const OWNER_ACCOUNT = {
  id: "acct_owner",
  username: "Grace.Hopper",
  role: "admin",
};
const MODE_OFF = { mode: "off", caller: { kind: "owner", account: null } };
const SIGNED_OUT = { mode: "on", caller: { kind: "unauthenticated" } };
const OWNER = { mode: "on", caller: { kind: "owner", account: OWNER_ACCOUNT } };
const ADMIN = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "acct_ops", username: "ops_team", role: "admin" },
  },
};
const USER = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: "acct_alice", username: "alice", role: "user" },
  },
};

const READY_USER_INVITE: InviteLinkStatus = {
  status: "ready",
  role: "user",
  inviter: "maria-k",
  usesLeft: 1,
};
const READY_ADMIN_INVITE: InviteLinkStatus = {
  status: "ready",
  role: "admin",
  inviter: "sam.lee",
  usesLeft: 3,
};

const initialHref = window.location.href;
const fetchMock = vi.fn<typeof fetch>();
let whoamiCalls: WhoamiCall[] = [];

function wire(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function whoamiCall(index: number): WhoamiCall {
  if (index >= whoamiCalls.length) {
    throw new Error(`Expected whoami request #${index + 1}`);
  }
  return whoamiCalls[index];
}

function signalOf(call: WhoamiCall): AbortSignal {
  const signal = call.init?.signal;
  if (!signal) throw new Error("Expected the whoami request to be abortable");
  return signal;
}

function whoamiUrl(path: string): string {
  return `${window.location.origin}${path}v1/auth/whoami`;
}

function requestedUrls(): (RequestInfo | URL)[] {
  return fetchMock.mock.calls.map(([input]) => input);
}

function requestedMethods(): (string | undefined)[] {
  return fetchMock.mock.calls.map(([, init]) => init?.method);
}

function loaderCall<T>(calls: LoaderCall<T>[], index: number): LoaderCall<T> {
  if (index >= calls.length) {
    throw new Error(`Expected link check #${index + 1}`);
  }
  return calls[index];
}

function deferredLoader<T>() {
  const calls: LoaderCall<T>[] = [];
  const load = vi.fn<LinkStatusLoader<T>>(
    (code, signal) =>
      new Promise<T>((resolve, reject) => {
        calls.push({ code, signal, resolve, reject });
      }),
  );
  return { calls, load };
}

function workspaceProbe() {
  const log: string[] = [];
  function Workspace() {
    log.push("render");
    useEffect(() => {
      log.push("mount");
      return () => {
        log.push("unmount");
      };
    }, []);
    return <p>{WORKSPACE}</p>;
  }
  return { log, Workspace };
}

function count(log: string[], entry: string): number {
  return log.filter((item) => item === entry).length;
}

function gateFixture(url: string) {
  window.history.replaceState(null, "", url);
  const probe = workspaceProbe();
  const invites = deferredLoader<InviteLinkStatus>();
  const resets = deferredLoader<ResetLinkStatus>();
  const element = (
    <AuthGate loadInvite={invites.load} loadReset={resets.load}>
      <probe.Workspace />
    </AuthGate>
  );
  return {
    element,
    invites,
    log: probe.log,
    resets,
    Workspace: probe.Workspace,
  };
}

function setup(url: string) {
  const fixture = gateFixture(url);
  const view = render(fixture.element);
  return { ...fixture, view };
}

function follow(url: string, event: "hashchange" | "popstate") {
  window.history.pushState(null, "", url);
  window.dispatchEvent(new Event(event));
}

function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 20));
}

function watchConsole(): () => string {
  const spies = (["debug", "error", "info", "log", "warn"] as const).map(
    (method) => vi.spyOn(console, method).mockImplementation(() => undefined),
  );
  return () =>
    spies
      .flatMap((spy) => spy.mock.calls.flat() as unknown[])
      .map((argument) => String(argument))
      .join("\n");
}

beforeEach(() => {
  whoamiCalls = [];
  fetchMock.mockReset();
  fetchMock.mockImplementation(
    (input, init) =>
      new Promise<Response>((resolve, reject) => {
        whoamiCalls.push({ input, init, reply: resolve, fail: reject });
      }),
  );
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe("AuthGate session", () => {
  it.each([
    ["multi-user off", MODE_OFF],
    ["the owner", OWNER],
    ["a signed-in admin", ADMIN],
    ["a signed-in user", USER],
  ])(
    "opens the workspace for %s only after the session check",
    async (_caller, session) => {
      const gate = setup("/");

      expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
      expect(gate.log).toStrictEqual([]);
      expect(requestedUrls()).toStrictEqual([whoamiUrl("/")]);
      expect(requestedMethods()).toStrictEqual(["GET"]);

      whoamiCall(0).reply(wire(session));

      expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
      expect(count(gate.log, "mount")).toBe(1);
      expect(count(gate.log, "unmount")).toBe(0);
      expect(screen.queryByRole("status")).not.toBeInTheDocument();
      expect(
        screen.queryByRole("heading", { name: SIGN_IN }),
      ).not.toBeInTheDocument();
      expect(gate.invites.load).not.toHaveBeenCalled();
      expect(gate.resets.load).not.toHaveBeenCalled();
      expect(fetchMock).toHaveBeenCalledTimes(1);
      expect(window.localStorage).toHaveLength(0);
      expect(window.sessionStorage).toHaveLength(0);
    },
  );

  it.each(["/", "/#/sign-in", "/#/sign-in/again", "/#/chat/chat-1"])(
    "shows only the sign-in screen to a signed-out browser at %s",
    async (url) => {
      const gate = setup(url);

      whoamiCall(0).reply(wire(SIGNED_OUT));

      expect(
        await screen.findByRole("heading", { name: SIGN_IN }),
      ).toBeInTheDocument();
      expect(screen.queryByText(WORKSPACE)).not.toBeInTheDocument();
      expect(gate.log).toStrictEqual([]);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    },
  );

  it.each<[string, (call: WhoamiCall) => void]>([
    [
      "the request fails",
      (call) => call.fail(new TypeError("Failed to fetch")),
    ],
    ["the server answers 503", (call) => call.reply(wire(USER, 503))],
    [
      "the body is not JSON",
      (call) => call.reply(new Response("<html>", { status: 200 })),
    ],
    [
      "an owner is not an admin",
      (call) =>
        call.reply(
          wire({
            mode: "on",
            caller: {
              kind: "owner",
              account: { ...OWNER_ACCOUNT, role: "user" },
            },
          }),
        ),
    ],
    [
      "multi-user off names an account",
      (call) =>
        call.reply(
          wire({
            mode: "off",
            caller: { kind: "owner", account: OWNER_ACCOUNT },
          }),
        ),
    ],
  ])("keeps the workspace closed when %s", async (_failure, answer) => {
    const gate = setup("/");

    answer(whoamiCall(0));

    const alert = await screen.findByRole("alert");
    expect(
      within(alert).getByRole("heading", { name: SESSION_FAILED }),
    ).toBeInTheDocument();
    expect(
      within(alert).getByRole("button", { name: "Try again" }),
    ).toBeInTheDocument();
    await settle();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(gate.log).toStrictEqual([]);
    expect(
      screen.queryByRole("heading", { name: SIGN_IN }),
    ).not.toBeInTheDocument();
  });

  it("checks the session again only when the visitor asks", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const gate = setup("/");

    whoamiCall(0).fail(new TypeError("Failed to fetch"));
    const retry = await screen.findByRole("button", { name: "Try again" });
    await vi.advanceTimersByTimeAsync(TEN_MINUTES);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    vi.useRealTimers();

    await userEvent.setup().click(retry);

    expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(requestedUrls()).toStrictEqual([whoamiUrl("/"), whoamiUrl("/")]);
    expect(gate.log).toStrictEqual([]);

    whoamiCall(1).reply(wire(USER));

    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(count(gate.log, "mount")).toBe(1);
  });

  it("aborts the session check on unmount", () => {
    const gate = setup("/");
    const call = whoamiCall(0);
    expect(signalOf(call).aborted).toBe(false);

    gate.view.unmount();

    expect(signalOf(call).aborted).toBe(true);
    expect(gate.log).toStrictEqual([]);
  });

  it("ignores the aborted StrictMode request even when it answers last", async () => {
    const gate = gateFixture("/");
    render(<StrictMode>{gate.element}</StrictMode>);

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(signalOf(whoamiCall(0)).aborted).toBe(true);
    expect(signalOf(whoamiCall(1)).aborted).toBe(false);

    whoamiCall(1).reply(wire(SIGNED_OUT));
    expect(
      await screen.findByRole("heading", { name: SIGN_IN }),
    ).toBeInTheDocument();

    whoamiCall(0).reply(wire(USER));
    await settle();

    expect(screen.getByRole("heading", { name: SIGN_IN })).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByText(WORKSPACE)).not.toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
  });

  it("opens the workspace once the active StrictMode request allows it", async () => {
    const gate = gateFixture("/");
    render(<StrictMode>{gate.element}</StrictMode>);

    whoamiCall(0).reply(wire(SIGNED_OUT));
    await settle();
    expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);

    whoamiCall(1).reply(wire(ADMIN));

    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(gate.log).toStrictEqual([
      "render",
      "render",
      "mount",
      "unmount",
      "mount",
    ]);
  });
});

describe("AuthGate project changes", () => {
  it("drops a pending session check from the previous project", async () => {
    const gate = setup("/p/atlas/");
    const atlas = whoamiCall(0);

    follow("/p/beacon/", "popstate");

    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    expect(signalOf(atlas).aborted).toBe(true);
    expect(requestedUrls()).toStrictEqual([
      whoamiUrl("/p/atlas/"),
      whoamiUrl("/p/beacon/"),
    ]);

    atlas.reply(wire(USER));
    await settle();
    expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);

    whoamiCall(1).reply(wire(SIGNED_OUT));

    expect(
      await screen.findByRole("heading", { name: SIGN_IN }),
    ).toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
  });

  it("closes the workspace and checks again whenever the project changes", async () => {
    const gate = setup("/p/atlas/");
    whoamiCall(0).reply(wire(USER));
    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    const renders = count(gate.log, "render");

    follow("/p/beacon/", "popstate");

    expect(
      await screen.findByRole("status", { name: OPENING }),
    ).toBeInTheDocument();
    expect(screen.queryByText(WORKSPACE)).not.toBeInTheDocument();
    expect(count(gate.log, "unmount")).toBe(1);
    expect(count(gate.log, "render")).toBe(renders);

    whoamiCall(1).reply(wire(OWNER));
    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(count(gate.log, "mount")).toBe(2);

    follow("/p/atlas/", "popstate");

    expect(
      await screen.findByRole("status", { name: OPENING }),
    ).toBeInTheDocument();
    expect(requestedUrls()).toStrictEqual([
      whoamiUrl("/p/atlas/"),
      whoamiUrl("/p/beacon/"),
      whoamiUrl("/p/atlas/"),
    ]);

    whoamiCall(2).reply(wire(SIGNED_OUT));

    expect(
      await screen.findByRole("heading", { name: SIGN_IN }),
    ).toBeInTheDocument();
    expect(count(gate.log, "mount")).toBe(2);
    expect(count(gate.log, "unmount")).toBe(2);
  });
});

describe("AuthGate in-app navigation", () => {
  it.each(["pushState", "replaceState"] as const)(
    "checks the new project and drops stale answers after %s",
    async (method) => {
      const gate = setup("/p/atlas/");
      whoamiCall(0).reply(wire(OWNER));
      await screen.findByText(WORKSPACE);

      window.history[method](null, "", "/p/beacon/");
      await screen.findByRole("status", { name: OPENING });
      expect(screen.queryByText(WORKSPACE)).toBeNull();
      expect(count(gate.log, "unmount")).toBe(1);
      await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));

      History.prototype.replaceState.call(
        window.history,
        null,
        "",
        "/p/atlas/",
      );
      window.dispatchEvent(new Event("popstate"));
      await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(3));
      expect(signalOf(whoamiCall(1)).aborted).toBe(true);
      expect(requestedUrls()).toStrictEqual([
        whoamiUrl("/p/atlas/"),
        whoamiUrl("/p/beacon/"),
        whoamiUrl("/p/atlas/"),
      ]);
      whoamiCall(1).reply(wire(USER));
      whoamiCall(2).reply(wire(SIGNED_OUT));
      await screen.findByRole("heading", { name: SIGN_IN });
      expect(count(gate.log, "mount")).toBe(1);
    },
  );

  it("replaces invite checks and aborts them even without a hashchange", async () => {
    const gate = setup("/p/atlas/#/chat/chat-1");
    whoamiCall(0).reply(wire(USER));
    await screen.findByText(WORKSPACE);
    window.history.pushState(null, "", `#/invite/${CODE}`);
    await screen.findByText(CHECKING_INVITE);
    const first = loaderCall(gate.invites.calls, 0);
    expect(screen.queryByText(WORKSPACE)).toBeNull();
    window.history.replaceState(null, "", `#/invite/${CODE_B}`);
    await waitFor(() => expect(gate.invites.load).toHaveBeenCalledTimes(2));
    expect(first.signal.aborted).toBe(true);
    first.resolve(READY_USER_INVITE);
    loaderCall(gate.invites.calls, 1).resolve(READY_ADMIN_INVITE);
    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toHaveAttribute("action", `v1/auth/invite/${CODE_B}`);
    expect(document.body).not.toHaveTextContent("maria-k");
    History.prototype.replaceState.call(
      window.history,
      null,
      "",
      "#/chat/chat-1",
    );
    window.dispatchEvent(new Event("hashchange"));
    await screen.findByText(WORKSPACE);
    expect(count(gate.log, "mount")).toBe(2);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("rechecks a reset link moved to another project", async () => {
    const gate = setup(`/p/atlas/#/reset/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_RESET);
    const first = loaderCall(gate.resets.calls, 0);
    window.history.pushState(null, "", `/p/beacon/#/reset/${CODE}`);
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    expect(first.signal.aborted).toBe(true);
    first.resolve({ status: "ready", account: "alice" });
    whoamiCall(1).reply(wire(SIGNED_OUT));
    await waitFor(() => expect(gate.resets.load).toHaveBeenCalledTimes(2));
    loaderCall(gate.resets.calls, 1).resolve({
      status: "ready",
      account: "bob",
    });
    expect(
      await screen.findByRole("form", { name: RESET_FORM }),
    ).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
    expect(document.body).toHaveTextContent("for bob");
    expect(document.body).not.toHaveTextContent("alice");
  });

  it.each([
    ["pushState", `#/invite/${TOKEN}%2Fextra`, "This invite link is not valid"],
    ["replaceState", `#/reset/${TOKEN}/extra`, "Reset link unavailable"],
  ] as const)(
    "closes the workspace on invalid %s links",
    async (method, hash, heading) => {
      const gate = setup("/p/atlas/");
      whoamiCall(0).reply(wire(OWNER));
      await screen.findByText(WORKSPACE);
      window.history[method](null, "", hash);
      await screen.findByRole("heading", { name: heading });
      expect(screen.queryByText(WORKSPACE)).toBeNull();
      expect(document.documentElement.outerHTML).not.toContain(TOKEN);
      expect(gate.invites.load).not.toHaveBeenCalled();
      expect(gate.resets.load).not.toHaveBeenCalled();
    },
  );

  it("observes native Navigation API changes without wrapping history", async () => {
    const navigation = new EventTarget();
    vi.stubGlobal("navigation", navigation);
    const { view } = setup("/p/atlas/");
    whoamiCall(0).reply(wire(USER));
    await screen.findByText(WORKSPACE);
    expect(
      Object.prototype.hasOwnProperty.call(window.history, "replaceState"),
    ).toBe(false);
    History.prototype.replaceState.call(window.history, null, "", "/p/beacon/");
    navigation.dispatchEvent(new Event("currententrychange"));
    await screen.findByRole("status", { name: OPENING });
    expect(screen.queryByText(WORKSPACE)).toBeNull();
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    view.unmount();
    expect(signalOf(whoamiCall(1)).aborted).toBe(true);
  });
});

describe("AuthGate routes", () => {
  it("only reports wrong credentials for the canonical login redirect", async () => {
    const gate = setup("/p/atlas/#/sign-in?error=invalid");
    whoamiCall(0).reply(wire(SIGNED_OUT));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Wrong username or password.",
    );
    window.history.replaceState(
      null,
      "",
      "/p/atlas/#/sign-in?error=invalid&other",
    );
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect(screen.getByRole("form", { name: SIGN_IN })).toHaveAttribute(
      "action",
      "v1/auth/login",
    );
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(gate.log).toStrictEqual([]);
  });

  it.each([
    `#/invite/${CODE}`,
    `#/reset/${CODE}`,
    "#/sign-in",
    `#/invite/${TOKEN}%2F`,
  ])("keeps the original app at %s when multi-user is off", async (hash) => {
    const gate = setup(`/${hash}`);

    whoamiCall(0).reply(wire(MODE_OFF));

    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(count(gate.log, "mount")).toBe(1);
    expect(gate.invites.load).not.toHaveBeenCalled();
    expect(gate.resets.load).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("heading", { name: SIGN_IN }),
    ).not.toBeInTheDocument();
  });

  it.each([
    ["the owner", OWNER],
    ["a signed-in admin", ADMIN],
    ["a signed-in user", USER],
  ])(
    "opens a deliberate invite link for %s instead of the workspace",
    async (_caller, session) => {
      const gate = setup(`/#/invite/${CODE}`);

      whoamiCall(0).reply(wire(session));

      expect(await screen.findByText(CHECKING_INVITE)).toBeInTheDocument();
      expect(gate.invites.calls.map(({ code }) => code)).toStrictEqual([CODE]);
      loaderCall(gate.invites.calls, 0).resolve(READY_USER_INVITE);
      expect(
        await screen.findByRole("form", { name: JOIN_FORM }),
      ).toBeInTheDocument();
      expect(gate.log).toStrictEqual([]);

      follow("/#/chat/chat-1", "hashchange");

      expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
      expect(count(gate.log, "mount")).toBe(1);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    },
  );

  it("opens a deliberate reset link for a signed-in user instead of the workspace", async () => {
    const gate = setup(`/#/reset/${CODE}`);

    whoamiCall(0).reply(wire(USER));

    expect(await screen.findByText(CHECKING_RESET)).toBeInTheDocument();
    loaderCall(gate.resets.calls, 0).resolve({
      status: "ready",
      account: "alice",
    });
    expect(
      await screen.findByRole("form", { name: RESET_FORM }),
    ).toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
    expect(gate.invites.load).not.toHaveBeenCalled();
  });

  it("shows the workspace to a signed-in caller who follows a sign-in link", async () => {
    const gate = setup("/#/sign-in");

    whoamiCall(0).reply(wire(USER));

    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(count(gate.log, "mount")).toBe(1);
    expect(
      screen.queryByRole("heading", { name: SIGN_IN }),
    ).not.toBeInTheDocument();
  });

  it("keeps the session and the workspace across ordinary hash navigation", async () => {
    const gate = setup("/#/chat/chat-1");
    whoamiCall(0).reply(wire(USER));
    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();

    follow("/#/chat/chat-2", "hashchange");
    follow("/#/settings", "hashchange");
    await settle();

    expect(screen.getByText(WORKSPACE)).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(count(gate.log, "mount")).toBe(1);
    expect(count(gate.log, "unmount")).toBe(0);
  });

  it("lets the sign-in form post natively without a script login", async () => {
    const submissions: {
      action: string | null;
      prevented: boolean;
      entries: [string, FormDataEntryValue][];
    }[] = [];
    const record = (event: Event) => {
      if (!(event.target instanceof HTMLFormElement)) {
        throw new Error("Expected a native form submission");
      }
      submissions.push({
        action: event.target.getAttribute("action"),
        prevented: event.defaultPrevented,
        entries: Array.from(new FormData(event.target).entries()),
      });
      event.preventDefault();
    };
    document.addEventListener("submit", record);
    try {
      const user = userEvent.setup();
      setup("/p/atlas/");
      whoamiCall(0).reply(wire(SIGNED_OUT));
      await screen.findByRole("heading", { name: SIGN_IN });

      await user.type(screen.getByLabelText("Username"), "alice");
      await user.type(screen.getByLabelText("Password"), "correct horse");
      await user.click(screen.getByRole("button", { name: "Sign in" }));

      expect(submissions).toStrictEqual([
        {
          action: "v1/auth/login",
          prevented: false,
          entries: [
            ["username", "alice"],
            ["password", "correct horse"],
          ],
        },
      ]);
      expect(requestedUrls()).toStrictEqual([whoamiUrl("/p/atlas/")]);
      expect(requestedMethods()).toStrictEqual(["GET"]);
    } finally {
      document.removeEventListener("submit", record);
    }
  });
});

describe("browser auth change notices", () => {
  const notice = "refact:browser-session-changed";
  const marker = "refact:native-auth-form:/p/atlas/";

  it.each([
    ["login", "", OWNER, true],
    ["login", "#/sign-in?error=invalid", SIGNED_OUT, false],
    ["invite", "", USER, true],
    ["invite", "", { malformed: true }, false],
    ["logout", "#/sign-in", SIGNED_OUT, true],
  ] as const)(
    "notifies other tabs only after verified native %s: %s %j",
    async (action, hash, result, published) => {
      window.history.replaceState(null, "", `/p/atlas/${hash}`);
      window.localStorage.removeItem(notice);
      window.sessionStorage.setItem(marker, action);
      try {
        const { unmount } = render(
          <StrictMode>
            <AuthGate
              loadInvite={deferredLoader<InviteLinkStatus>().load}
              loadReset={deferredLoader<ResetLinkStatus>().load}
              browserSession={{
                pauseBus: vi.fn(),
                discardWorkspace: vi.fn(),
                watchReconnect: () => () => undefined,
              }}
            >
              <p>{WORKSPACE}</p>
            </AuthGate>
          </StrictMode>,
        );
        expect(window.localStorage.getItem(notice)).toBeNull();
        expect(signalOf(whoamiCall(0)).aborted).toBe(true);
        whoamiCall(1).reply(wire(result));
        await waitFor(() =>
          expect(screen.queryByRole("status", { name: OPENING })).toBeNull(),
        );
        const value = window.localStorage.getItem(notice);
        if (published) expect(value).toMatch(/^\d+:0\.\d+$/);
        else expect(value).toBeNull();
        whoamiCall(0).reply(wire(OWNER));
        await settle();
        expect(window.localStorage.getItem(notice)).toBe(value);

        fireEvent(
          window,
          new StorageEvent("storage", { key: notice, newValue: "new" }),
        );
        const pending = signalOf(whoamiCall(2));
        unmount();
        expect(pending.aborted).toBe(true);
        fireEvent(
          window,
          new StorageEvent("storage", { key: notice, newValue: "later" }),
        );
        expect(whoamiCalls).toHaveLength(3);
      } finally {
        window.localStorage.removeItem(notice);
        window.sessionStorage.removeItem(marker);
      }
    },
  );
});

describe("AuthGate invite links", () => {
  it("checks the exact invite code, then shows its facts and native form", async () => {
    const gate = setup(`/p/atlas/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));

    expect(await screen.findByText(CHECKING_INVITE)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    const check = loaderCall(gate.invites.calls, 0);
    expect(gate.invites.calls).toHaveLength(1);
    expect(check.code).toBe(CODE);
    expect(check.signal.aborted).toBe(false);

    check.resolve(READY_ADMIN_INVITE);

    const form = await screen.findByRole("form", { name: JOIN_FORM });
    expect(form).toHaveAttribute("action", `v1/auth/invite/${CODE}`);
    expect(document.body).toHaveTextContent("sam.lee invited you as an Admin.");
    expect(document.body).toHaveTextContent(
      "This link can be used 3 more times.",
    );
    expect(gate.log).toStrictEqual([]);
    expect(gate.resets.load).not.toHaveBeenCalled();
    expect(requestedMethods()).toStrictEqual(["GET"]);
  });

  it("shows an unusable invite with its inviter and no form", async () => {
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_INVITE);

    loaderCall(gate.invites.calls, 0).resolve({
      status: "unavailable",
      inviter: "maria-k",
    });

    expect(
      await screen.findByRole("heading", {
        name: "This invite link can't be used",
      }),
    ).toBeInTheDocument();
    expect(document.body).toHaveTextContent("Ask maria-k for a new link.");
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
  });

  it("checks the invite again only when the visitor asks", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_INVITE);

    loaderCall(gate.invites.calls, 0).reject(new TypeError("Failed to fetch"));

    const alert = await screen.findByRole("alert");
    expect(
      within(alert).getByRole("heading", { name: INVITE_FAILED }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(TEN_MINUTES);
    expect(gate.invites.load).toHaveBeenCalledTimes(1);
    vi.useRealTimers();

    await userEvent
      .setup()
      .click(within(alert).getByRole("button", { name: "Try again" }));

    expect(screen.getByText(CHECKING_INVITE)).toBeInTheDocument();
    expect(gate.invites.calls.map(({ code }) => code)).toStrictEqual([
      CODE,
      CODE,
    ]);
    loaderCall(gate.invites.calls, 1).resolve(READY_USER_INVITE);
    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toHaveAttribute("action", `v1/auth/invite/${CODE}`);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(gate.log).toStrictEqual([]);
  });

  it("drops invite A's late answer after the link changes to invite B", async () => {
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_INVITE);
    const first = loaderCall(gate.invites.calls, 0);

    follow(`/#/invite/${CODE_B}`, "hashchange");

    await waitFor(() => expect(gate.invites.load).toHaveBeenCalledTimes(2));
    expect(first.signal.aborted).toBe(true);
    const second = loaderCall(gate.invites.calls, 1);
    expect(second.code).toBe(CODE_B);

    first.resolve(READY_USER_INVITE);
    await settle();
    expect(screen.getByText(CHECKING_INVITE)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("maria-k");

    second.resolve(READY_ADMIN_INVITE);

    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toHaveAttribute("action", `v1/auth/invite/${CODE_B}`);
    expect(document.body).toHaveTextContent("sam.lee invited you as an Admin.");
    expect(document.body).not.toHaveTextContent("maria-k");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("hides invite A's facts as soon as the link changes to invite B", async () => {
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_INVITE);
    loaderCall(gate.invites.calls, 0).resolve(READY_USER_INVITE);
    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toHaveAttribute("action", `v1/auth/invite/${CODE}`);

    follow(`/#/invite/${CODE_B}`, "hashchange");

    expect(await screen.findByText(CHECKING_INVITE)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("maria-k");
    expect(gate.invites.calls.map(({ code }) => code)).toStrictEqual([
      CODE,
      CODE_B,
    ]);
  });

  it("asks the new loader and hides the old answer when the invite transport changes", async () => {
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_INVITE);
    loaderCall(gate.invites.calls, 0).resolve(READY_USER_INVITE);
    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toBeInTheDocument();
    const next = deferredLoader<InviteLinkStatus>();

    gate.view.rerender(
      <AuthGate loadInvite={next.load} loadReset={gate.resets.load}>
        <gate.Workspace />
      </AuthGate>,
    );

    expect(screen.getByText(CHECKING_INVITE)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("maria-k");
    expect(gate.invites.load).toHaveBeenCalledTimes(1);
    expect(next.calls.map(({ code }) => code)).toStrictEqual([CODE]);

    loaderCall(next.calls, 0).resolve(READY_ADMIN_INVITE);

    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toBeInTheDocument();
    expect(document.body).toHaveTextContent("sam.lee invited you as an Admin.");
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(gate.log).toStrictEqual([]);
  });

  it.each([
    ["a signed-out browser", SIGNED_OUT],
    ["a signed-in user", USER],
  ])(
    "refuses an invalid invite link for %s without checking or echoing it",
    async (_caller, session) => {
      const printed = watchConsole();
      const gate = setup(`/#/invite/${TOKEN}%2Fextra`);

      whoamiCall(0).reply(wire(session));

      expect(
        await screen.findByRole("heading", {
          name: "This invite link is not valid",
        }),
      ).toBeInTheDocument();
      expect(screen.queryByRole("form")).not.toBeInTheDocument();
      expect(gate.invites.load).not.toHaveBeenCalled();
      expect(gate.resets.load).not.toHaveBeenCalled();
      expect(document.documentElement.outerHTML).not.toContain(TOKEN);
      expect(printed()).not.toContain(TOKEN);
      expect(requestedUrls()).toStrictEqual([whoamiUrl("/")]);
      expect(gate.log).toStrictEqual([]);
    },
  );
});

describe("AuthGate reset links", () => {
  it("checks the exact reset code, then names the account from the check", async () => {
    const gate = setup(`/p/atlas/#/reset/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));

    expect(await screen.findByText(CHECKING_RESET)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    const check = loaderCall(gate.resets.calls, 0);
    expect(gate.resets.calls).toHaveLength(1);
    expect(check.code).toBe(CODE);
    expect(check.signal.aborted).toBe(false);

    check.resolve({ status: "ready", account: "alice" });

    const form = await screen.findByRole("form", { name: RESET_FORM });
    expect(form).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
    expect(document.body).toHaveTextContent("for alice");
    expect(gate.log).toStrictEqual([]);
    expect(gate.invites.load).not.toHaveBeenCalled();
  });

  it("shows an unusable reset link without a form", async () => {
    const gate = setup(`/#/reset/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_RESET);

    loaderCall(gate.resets.calls, 0).resolve({ status: "unavailable" });

    expect(
      await screen.findByRole("heading", { name: "Reset link unavailable" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
  });

  it("checks the reset link again only when the visitor asks", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const gate = setup(`/#/reset/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_RESET);

    loaderCall(gate.resets.calls, 0).reject(new TypeError("Failed to fetch"));

    const alert = await screen.findByRole("alert");
    expect(
      within(alert).getByRole("heading", { name: RESET_FAILED }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(TEN_MINUTES);
    expect(gate.resets.load).toHaveBeenCalledTimes(1);
    vi.useRealTimers();

    await userEvent
      .setup()
      .click(within(alert).getByRole("button", { name: "Try again" }));

    expect(screen.getByText(CHECKING_RESET)).toBeInTheDocument();
    expect(gate.resets.calls.map(({ code }) => code)).toStrictEqual([
      CODE,
      CODE,
    ]);
    loaderCall(gate.resets.calls, 1).resolve({ status: "ready" });
    expect(
      await screen.findByRole("form", { name: RESET_FORM }),
    ).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("never shows reset A's account under reset B", async () => {
    const gate = setup(`/#/reset/${CODE}`);
    whoamiCall(0).reply(wire(SIGNED_OUT));
    await screen.findByText(CHECKING_RESET);
    const first = loaderCall(gate.resets.calls, 0);

    follow(`/#/reset/${CODE_B}`, "hashchange");

    await waitFor(() => expect(gate.resets.load).toHaveBeenCalledTimes(2));
    expect(first.signal.aborted).toBe(true);
    const second = loaderCall(gate.resets.calls, 1);
    expect(second.code).toBe(CODE_B);

    first.resolve({ status: "ready", account: "alice" });
    await settle();
    expect(screen.getByText(CHECKING_RESET)).toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("alice");

    second.resolve({ status: "ready", account: "bob" });

    expect(
      await screen.findByRole("form", { name: RESET_FORM }),
    ).toHaveAttribute("action", `v1/auth/reset/${CODE_B}`);
    expect(document.body).toHaveTextContent("for bob");
    expect(document.body).not.toHaveTextContent("alice");

    follow(`/#/reset/${CODE}`, "hashchange");

    expect(await screen.findByText(CHECKING_RESET)).toBeInTheDocument();
    expect(document.body).not.toHaveTextContent("bob");
    expect(gate.resets.calls.map(({ code }) => code)).toStrictEqual([
      CODE,
      CODE_B,
      CODE,
    ]);
  });

  it.each([
    ["a signed-out browser", SIGNED_OUT],
    ["the owner", OWNER],
  ])(
    "refuses an invalid reset link for %s without checking or echoing it",
    async (_caller, session) => {
      const printed = watchConsole();
      const gate = setup(`/#/reset/${TOKEN}/extra`);

      whoamiCall(0).reply(wire(session));

      expect(
        await screen.findByRole("heading", { name: "Reset link unavailable" }),
      ).toBeInTheDocument();
      expect(screen.queryByRole("form")).not.toBeInTheDocument();
      expect(gate.resets.load).not.toHaveBeenCalled();
      expect(gate.invites.load).not.toHaveBeenCalled();
      expect(document.documentElement.outerHTML).not.toContain(TOKEN);
      expect(printed()).not.toContain(TOKEN);
      expect(requestedUrls()).toStrictEqual([whoamiUrl("/")]);
      expect(gate.log).toStrictEqual([]);
    },
  );
});

describe("AuthGate link cancellation", () => {
  it("aborts a pending link check when the visitor leaves the link or the gate unmounts", async () => {
    const gate = setup(`/#/invite/${CODE}`);
    whoamiCall(0).reply(wire(USER));
    await screen.findByText(CHECKING_INVITE);
    const invite = loaderCall(gate.invites.calls, 0);

    follow("/#/chat/chat-1", "hashchange");

    expect(await screen.findByText(WORKSPACE)).toBeInTheDocument();
    expect(invite.signal.aborted).toBe(true);
    invite.resolve(READY_USER_INVITE);
    await settle();
    expect(screen.getByText(WORKSPACE)).toBeInTheDocument();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();

    follow(`/#/reset/${CODE}`, "hashchange");

    expect(await screen.findByText(CHECKING_RESET)).toBeInTheDocument();
    expect(count(gate.log, "unmount")).toBe(1);
    const reset = loaderCall(gate.resets.calls, 0);
    expect(reset.signal.aborted).toBe(false);

    gate.view.unmount();

    expect(reset.signal.aborted).toBe(true);
  });
});

describe("AuthGate link loader failures", () => {
  const FAILURES: [
    string,
    "return" | "throw",
    (code: string) => Promise<never>,
  ][] = [
    [
      "rejects",
      "return",
      (code) => Promise.reject(new Error(`Link ${code} failed: ${TOKEN}`)),
    ],
    [
      "throws before returning a promise",
      "throw",
      (code) => {
        throw new Error(`Link ${code} failed: ${TOKEN}`);
      },
    ],
  ];

  it.each(FAILURES)(
    "shows the fixed invite retry screen when the loader %s, then retries only when asked",
    async (_failure, result, fail) => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      const printed = watchConsole();
      const gate = setup(`/#/invite/${CODE}`);
      gate.invites.load.mockImplementationOnce(fail);

      whoamiCall(0).reply(wire(USER));

      const alert = await screen.findByRole("alert");
      expect(
        gate.invites.load.mock.results.map(({ type }) => type),
      ).toStrictEqual([result]);
      expect(alert.textContent).toBe(`${INVITE_FAILED}Try again`);
      expect(screen.queryByText(CHECKING_INVITE)).not.toBeInTheDocument();
      expect(screen.queryByRole("form")).not.toBeInTheDocument();
      expect(document.body).not.toHaveTextContent("alice");
      expect(document.documentElement.outerHTML).not.toContain(TOKEN);
      expect(document.documentElement.outerHTML).not.toContain(CODE);
      expect(gate.log).toStrictEqual([]);
      await vi.advanceTimersByTimeAsync(TEN_MINUTES);
      expect(gate.invites.load).toHaveBeenCalledTimes(1);
      vi.useRealTimers();

      await userEvent
        .setup()
        .click(within(alert).getByRole("button", { name: "Try again" }));

      expect(screen.getByText(CHECKING_INVITE)).toBeInTheDocument();
      expect(gate.invites.load.mock.calls.map(([code]) => code)).toStrictEqual([
        CODE,
        CODE,
      ]);
      loaderCall(gate.invites.calls, 0).resolve(READY_USER_INVITE);
      expect(
        await screen.findByRole("form", { name: JOIN_FORM }),
      ).toHaveAttribute("action", `v1/auth/invite/${CODE}`);
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expect(gate.log).toStrictEqual([]);
      expect(fetchMock).toHaveBeenCalledTimes(1);
      expect(printed()).not.toContain(TOKEN);
    },
  );

  it.each(FAILURES)(
    "shows the fixed reset retry screen when the loader %s, then retries only when asked",
    async (_failure, result, fail) => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      const printed = watchConsole();
      const gate = setup(`/#/reset/${CODE}`);
      gate.resets.load.mockImplementationOnce(fail);

      whoamiCall(0).reply(wire(USER));

      const alert = await screen.findByRole("alert");
      expect(
        gate.resets.load.mock.results.map(({ type }) => type),
      ).toStrictEqual([result]);
      expect(alert.textContent).toBe(`${RESET_FAILED}Try again`);
      expect(screen.queryByText(CHECKING_RESET)).not.toBeInTheDocument();
      expect(screen.queryByRole("form")).not.toBeInTheDocument();
      expect(document.body).not.toHaveTextContent("alice");
      expect(document.documentElement.outerHTML).not.toContain(TOKEN);
      expect(document.documentElement.outerHTML).not.toContain(CODE);
      expect(gate.log).toStrictEqual([]);
      await vi.advanceTimersByTimeAsync(TEN_MINUTES);
      expect(gate.resets.load).toHaveBeenCalledTimes(1);
      vi.useRealTimers();

      await userEvent
        .setup()
        .click(within(alert).getByRole("button", { name: "Try again" }));

      expect(screen.getByText(CHECKING_RESET)).toBeInTheDocument();
      expect(gate.resets.load.mock.calls.map(([code]) => code)).toStrictEqual([
        CODE,
        CODE,
      ]);
      loaderCall(gate.resets.calls, 0).resolve({
        status: "ready",
        account: "alice",
      });
      expect(
        await screen.findByRole("form", { name: RESET_FORM }),
      ).toHaveAttribute("action", `v1/auth/reset/${CODE}`);
      expect(document.body).toHaveTextContent("for alice");
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expect(gate.log).toStrictEqual([]);
      expect(gate.invites.load).not.toHaveBeenCalled();
      expect(printed()).not.toContain(TOKEN);
    },
  );

  it("ignores a throw from the link check that StrictMode discarded", async () => {
    const printed = watchConsole();
    const gate = gateFixture(`/#/invite/${CODE}`);
    gate.invites.load.mockImplementationOnce((code) => {
      throw new Error(`Link ${code} failed: ${TOKEN}`);
    });
    render(<StrictMode>{gate.element}</StrictMode>);

    whoamiCall(1).reply(wire(USER));

    expect(await screen.findByText(CHECKING_INVITE)).toBeInTheDocument();
    await waitFor(() => expect(gate.invites.load).toHaveBeenCalledTimes(2));
    expect(
      gate.invites.load.mock.results.map(({ type }) => type),
    ).toStrictEqual(["throw", "return"]);
    const live = loaderCall(gate.invites.calls, 0);
    expect(live.signal.aborted).toBe(false);
    await settle();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByText(CHECKING_INVITE)).toBeInTheDocument();

    live.resolve(READY_USER_INVITE);

    expect(
      await screen.findByRole("form", { name: JOIN_FORM }),
    ).toHaveAttribute("action", `v1/auth/invite/${CODE}`);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(gate.log).toStrictEqual([]);
    expect(printed()).not.toContain(TOKEN);
  });
});
