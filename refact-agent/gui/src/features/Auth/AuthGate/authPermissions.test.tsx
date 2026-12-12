import {
  cleanup,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { parseWhoami } from "../../../services/refact/authApi";
import type { WhoamiSession } from "../../../services/refact/authApi";
import { AuthGate, useSessionPermissions } from ".";
import type {
  InviteLinkStatus,
  LinkStatusLoader,
  ResetLinkStatus,
  SessionPermission,
  SessionPermissions,
} from ".";
import { provideSessionPermissions } from "./authPermissions";

type WhoamiCall = {
  input: RequestInfo | URL;
  reply: (response: Response) => void;
  fail: (reason: unknown) => void;
};

type LoaderCall<T> = {
  code: string;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
};

type Grants = {
  allowed: SessionPermission[];
  refused: SessionPermission[];
};

const CODE = "K7QM-2XPA";
const PROBE = "Session permissions";
const OPENING = "Opening Refact…";
const SIGN_IN = "Sign in to Refact";
const SESSION_FAILED = "Couldn't check your sign-in";
const INVITE_FAILED = "Couldn't check your invite link";
const CHECKING_INVITE = "Checking your invite link…";
const CHECKING_RESET = "Checking your reset link…";
const JOIN_FORM = "Join Refact";
const RESET_FORM = "Choose a new password";

const PERMISSIONS: SessionPermission[] = [
  "manageUsers",
  "manageProjectSettings",
  "manageHostRuntime",
  "readKnowledge",
  "editKnowledge",
  "readCodeIntelligence",
  "editCodeIntelligence",
];

const EVERYTHING: Grants = { allowed: PERMISSIONS, refused: [] };
const ADMIN_GRANTS: Grants = {
  allowed: [
    "manageUsers",
    "manageProjectSettings",
    "readKnowledge",
    "editKnowledge",
    "readCodeIntelligence",
    "editCodeIntelligence",
  ],
  refused: ["manageHostRuntime"],
};
const USER_GRANTS: Grants = {
  allowed: ["readKnowledge", "readCodeIntelligence"],
  refused: [
    "manageUsers",
    "manageProjectSettings",
    "manageHostRuntime",
    "editKnowledge",
    "editCodeIntelligence",
  ],
};
const NOTHING: Grants = { allowed: [], refused: PERMISSIONS };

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

function whoamiUrl(path: string): string {
  return `${window.location.origin}${path}v1/auth/whoami`;
}

function requestedUrls(): (RequestInfo | URL)[] {
  return fetchMock.mock.calls.map(([input]) => input);
}

function deferredLoader<T>() {
  const calls: LoaderCall<T>[] = [];
  const load = vi.fn<LinkStatusLoader<T>>(
    (code) =>
      new Promise<T>((resolve, reject) => {
        calls.push({ code, resolve, reject });
      }),
  );
  return { calls, load };
}

function loaderCall<T>(calls: LoaderCall<T>[], index: number): LoaderCall<T> {
  if (index >= calls.length) {
    throw new Error(`Expected link check #${index + 1}`);
  }
  return calls[index];
}

function permissionProbe() {
  const events: string[] = [];
  const seen: SessionPermissions[] = [];
  function Probe() {
    const permissions = useSessionPermissions();
    seen.push(permissions);
    useEffect(() => {
      events.push("mount");
      return () => {
        events.push("unmount");
      };
    }, []);
    return (
      <ul aria-label={PROBE}>
        {PERMISSIONS.map((name) => (
          <li key={name}>{`${name}: ${
            permissions[name] ? "allowed" : "refused"
          }`}</li>
        ))}
      </ul>
    );
  }
  return { events, seen, Probe };
}

function setup(url: string) {
  window.history.replaceState(null, "", url);
  const probe = permissionProbe();
  const invites = deferredLoader<InviteLinkStatus>();
  const resets = deferredLoader<ResetLinkStatus>();
  render(
    <AuthGate loadInvite={invites.load} loadReset={resets.load}>
      <probe.Probe />
    </AuthGate>,
  );
  return { ...probe, invites, resets };
}

function follow(url: string) {
  window.history.pushState(null, "", url);
  window.dispatchEvent(new Event("popstate"));
}

function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 20));
}

function session(value: unknown): WhoamiSession {
  const parsed = parseWhoami(value);
  if (parsed === null) throw new Error("Expected a valid whoami session");
  return parsed;
}

function grantsOf(permissions: SessionPermissions): Grants {
  return {
    allowed: PERMISSIONS.filter((name) => permissions[name]),
    refused: PERMISSIONS.filter((name) => !permissions[name]),
  };
}

function shownGrants(): string[] {
  return within(screen.getByRole("list", { name: PROBE }))
    .getAllByRole("listitem")
    .map((item) => item.textContent ?? "");
}

function expectGrants(seen: SessionPermissions[], grants: Grants) {
  expect(seen.length).toBeGreaterThan(0);
  for (const permissions of seen) {
    expect(new Set(Object.keys(permissions))).toStrictEqual(
      new Set(PERMISSIONS),
    );
    expect(
      Object.values(permissions as Record<string, unknown>).filter(
        (value) => typeof value !== "boolean",
      ),
    ).toStrictEqual([]);
    expect(Object.isFrozen(permissions)).toBe(true);
    expect(grantsOf(permissions)).toStrictEqual(grants);
  }
  expect(shownGrants()).toStrictEqual(
    PERMISSIONS.map(
      (name) =>
        `${name}: ${grants.allowed.includes(name) ? "allowed" : "refused"}`,
    ),
  );
}

beforeEach(() => {
  whoamiCalls = [];
  fetchMock.mockReset();
  fetchMock.mockImplementation(
    (input) =>
      new Promise<Response>((resolve, reject) => {
        whoamiCalls.push({ input, reply: resolve, fail: reject });
      }),
  );
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe("useSessionPermissions inside AuthGate", () => {
  it.each<[string, unknown, Grants]>([
    ["the multi-user off owner", MODE_OFF, EVERYTHING],
    ["the owner", OWNER, EVERYTHING],
    ["an admin", ADMIN, ADMIN_GRANTS],
    ["a signed-in user", USER, USER_GRANTS],
  ])(
    "grants %s exactly its permissions once the session check answers",
    async (_caller, answer, grants) => {
      const probe = setup("/p/atlas/");

      expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
      expect(probe.events).toStrictEqual([]);
      expect(probe.seen).toStrictEqual([]);

      whoamiCall(0).reply(wire(answer));

      expect(
        await screen.findByRole("list", { name: PROBE }),
      ).toBeInTheDocument();
      expectGrants(probe.seen, grants);
      expect(probe.events).toStrictEqual(["mount"]);
      expect(fetchMock).toHaveBeenCalledTimes(1);
      expect(requestedUrls()).toStrictEqual([whoamiUrl("/p/atlas/")]);
      expect(window.localStorage).toHaveLength(0);
      expect(window.sessionStorage).toHaveLength(0);
    },
  );

  it.each<[string, unknown, Grants]>([
    [
      "a user named owner",
      {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: "owner", username: "owner", role: "user" },
        },
      },
      USER_GRANTS,
    ],
    [
      "an admin named owner",
      {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: "owner", username: "owner", role: "admin" },
        },
      },
      ADMIN_GRANTS,
    ],
  ])(
    "ignores usernames, routes and URL params for %s",
    async (_caller, answer, grants) => {
      const probe = setup(
        "/p/owner/?role=owner&admin=true&manageHostRuntime=1#/settings/host?role=owner",
      );

      whoamiCall(0).reply(wire(answer));

      expect(
        await screen.findByRole("list", { name: PROBE }),
      ).toBeInTheDocument();
      expectGrants(probe.seen, grants);
    },
  );

  it.each(["/p/atlas/", "/p/atlas/#/chat/chat-1"])(
    "never mounts the probe for a signed-out browser at %s",
    async (url) => {
      const probe = setup(url);

      whoamiCall(0).reply(wire(SIGNED_OUT));

      expect(
        await screen.findByRole("heading", { name: SIGN_IN }),
      ).toBeInTheDocument();
      await settle();
      expect(screen.queryByRole("list", { name: PROBE })).toBeNull();
      expect(probe.events).toStrictEqual([]);
      expect(probe.seen).toStrictEqual([]);
    },
  );

  it.each<[string, (call: WhoamiCall) => void]>([
    [
      "the session is unavailable",
      (call) => call.fail(new TypeError("Failed to fetch")),
    ],
    ["the server answers 503", (call) => call.reply(wire(OWNER, 503))],
    [
      "the body is not JSON",
      (call) => call.reply(new Response("<html>", { status: 200 })),
    ],
    [
      "the owner is not an admin",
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
      "the role is unknown",
      (call) =>
        call.reply(
          wire({
            mode: "on",
            caller: {
              kind: "account",
              account: { id: "acct_x", username: "x", role: "owner" },
            },
          }),
        ),
    ],
  ])(
    "grants nothing while %s, then only the retried session's permissions",
    async (_failure, answer) => {
      const probe = setup("/");

      answer(whoamiCall(0));

      const alert = await screen.findByRole("alert");
      expect(
        within(alert).getByRole("heading", { name: SESSION_FAILED }),
      ).toBeInTheDocument();
      await settle();
      expect(probe.events).toStrictEqual([]);
      expect(probe.seen).toStrictEqual([]);

      await userEvent
        .setup()
        .click(within(alert).getByRole("button", { name: "Try again" }));
      expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
      expect(probe.seen).toStrictEqual([]);

      whoamiCall(1).reply(wire(USER));

      expect(
        await screen.findByRole("list", { name: PROBE }),
      ).toBeInTheDocument();
      expectGrants(probe.seen, USER_GRANTS);
      expect(probe.events).toStrictEqual(["mount"]);
    },
  );

  it.each<
    [
      string,
      string,
      string,
      (gate: ReturnType<typeof setup>) => void,
      [string, string],
    ]
  >([
    [
      "an invite link",
      `/p/atlas/#/invite/${CODE}`,
      CHECKING_INVITE,
      (gate) =>
        loaderCall(gate.invites.calls, 0).resolve({
          status: "ready",
          role: "user",
          inviter: "maria-k",
          usesLeft: 1,
        }),
      ["form", JOIN_FORM],
    ],
    [
      "a reset link",
      `/p/atlas/#/reset/${CODE}`,
      CHECKING_RESET,
      (gate) =>
        loaderCall(gate.resets.calls, 0).resolve({
          status: "ready",
          account: "alice",
        }),
      ["form", RESET_FORM],
    ],
    [
      "a failed invite check",
      `/p/atlas/#/invite/${CODE}`,
      CHECKING_INVITE,
      (gate) =>
        loaderCall(gate.invites.calls, 0).reject(new Error("unavailable")),
      ["heading", INVITE_FAILED],
    ],
  ])(
    "keeps the owner's grants out of %s",
    async (_route, url, checking, answerLink, [role, name]) => {
      const gate = setup(url);

      whoamiCall(0).reply(wire(OWNER));

      expect(await screen.findByText(checking)).toBeInTheDocument();
      expect(gate.events).toStrictEqual([]);

      answerLink(gate);

      expect(await screen.findByRole(role, { name })).toBeInTheDocument();
      await settle();
      expect(screen.queryByRole("list", { name: PROBE })).toBeNull();
      expect(gate.events).toStrictEqual([]);
      expect(gate.seen).toStrictEqual([]);
    },
  );
});

describe("useSessionPermissions across project changes", () => {
  it("drops grants and checks again whenever the project changes", async () => {
    const probe = setup("/p/atlas/");
    whoamiCall(0).reply(wire(OWNER));
    expect(
      await screen.findByRole("list", { name: PROBE }),
    ).toBeInTheDocument();
    expectGrants(probe.seen.splice(0), EVERYTHING);

    follow("/p/beacon/");

    expect(
      await screen.findByRole("status", { name: OPENING }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("list", { name: PROBE })).toBeNull();
    expect(probe.events).toStrictEqual(["mount", "unmount"]);
    expect(probe.seen).toStrictEqual([]);

    whoamiCall(1).reply(wire(USER));

    expect(
      await screen.findByRole("list", { name: PROBE }),
    ).toBeInTheDocument();
    expectGrants(probe.seen.splice(0), USER_GRANTS);
    expect(probe.events).toStrictEqual(["mount", "unmount", "mount"]);

    follow("/p/atlas/");

    expect(
      await screen.findByRole("status", { name: OPENING }),
    ).toBeInTheDocument();
    whoamiCall(2).reply(wire(SIGNED_OUT));

    expect(
      await screen.findByRole("heading", { name: SIGN_IN }),
    ).toBeInTheDocument();
    expect(probe.seen).toStrictEqual([]);
    expect(probe.events).toStrictEqual([
      "mount",
      "unmount",
      "mount",
      "unmount",
    ]);
    expect(requestedUrls()).toStrictEqual([
      whoamiUrl("/p/atlas/"),
      whoamiUrl("/p/beacon/"),
      whoamiUrl("/p/atlas/"),
    ]);
  });

  it("ignores the previous project's late owner answer", async () => {
    const probe = setup("/p/atlas/");
    const atlas = whoamiCall(0);

    follow("/p/beacon/");
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));

    atlas.reply(wire(OWNER));
    await settle();
    expect(screen.getByRole("status", { name: OPENING })).toBeInTheDocument();
    expect(probe.events).toStrictEqual([]);
    expect(probe.seen).toStrictEqual([]);

    whoamiCall(1).reply(wire(USER));

    expect(
      await screen.findByRole("list", { name: PROBE }),
    ).toBeInTheDocument();
    expectGrants(probe.seen, USER_GRANTS);
  });
});

describe("useSessionPermissions outside AuthGate", () => {
  it("grants nothing without a provider", () => {
    const probe = permissionProbe();

    render(<probe.Probe />);

    expectGrants(probe.seen, NOTHING);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("grants nothing to an unauthenticated session", () => {
    const probe = permissionProbe();

    render(provideSessionPermissions(session(SIGNED_OUT), <probe.Probe />));

    expectGrants(probe.seen, NOTHING);
    expect(fetchMock).not.toHaveBeenCalled();
  });
});
