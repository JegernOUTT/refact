import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  parseWhoami,
  readWhoami,
  type WhoamiAccount,
  type WhoamiResult,
  type WhoamiSession,
} from "./authApi";

const OWNER_ID = "4d2dba1506d74865922aafc7407c4280";
const ADMIN_ID = "a3b510ca6e63402d93b75b1570e006ed";
const USER_ID = "b4773739a9af49749b92f7d0039a4f9a";
const RESET_CODE = "Qm9vdHN0cmFwLXJlc2V0LWNvZGUtMDAx";
const WIRE_ID = "acct_42";
const WIRE_NAME = "Ada Lovelace";

const MODE_OFF: WhoamiSession = {
  mode: "off",
  caller: { kind: "owner", account: null },
};
const SIGNED_OUT: WhoamiSession = {
  mode: "on",
  caller: { kind: "unauthenticated" },
};
const OWNER: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "owner",
    account: { id: OWNER_ID, username: "Grace.Hopper", role: "admin" },
  },
};
const ADMIN: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: ADMIN_ID, username: "ops_team", role: "admin" },
  },
};
const USER: WhoamiSession = {
  mode: "on",
  caller: {
    kind: "account",
    account: { id: USER_ID, username: "alice", role: "user" },
  },
};

const ownerAccount = { id: OWNER_ID, username: "Grace.Hopper", role: "admin" };
const userAccount = { id: USER_ID, username: "alice", role: "user" };
const wireAdmin: WhoamiAccount = {
  id: WIRE_ID,
  username: WIRE_NAME,
  role: "admin",
};
const wireUser: WhoamiAccount = { ...wireAdmin, role: "user" };

const REQUEST = {
  method: "GET",
  mode: "same-origin",
  credentials: "same-origin",
  cache: "no-store",
  redirect: "error",
};

const initialHref = window.location.href;
const fetchMock = vi.fn<typeof fetch>();

function textResponse(body: string, status = 200): Response {
  return new Response(body, {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function jsonResponse(value: unknown, status = 200): Response {
  return textResponse(JSON.stringify(value), status);
}

function abortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

function settleOnlyOnAbort() {
  fetchMock.mockImplementationOnce(
    (_input, init) =>
      new Promise<Response>((_resolve, reject) => {
        const signal = init?.signal;
        if (!signal) return;
        if (signal.aborted) {
          reject(abortError());
          return;
        }
        signal.addEventListener("abort", () => reject(abortError()), {
          once: true,
        });
      }),
  );
}

function signedIn(account: Record<string, unknown>): unknown {
  return { mode: "on", caller: { kind: "account", account } };
}

function onCaller(kind: string, account: unknown): unknown {
  return { mode: "on", caller: { kind, account } };
}

function without(
  record: Record<string, unknown>,
  key: string,
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(record).filter(([name]) => name !== key),
  );
}

beforeEach(() => {
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe("readWhoami", () => {
  it.each([true, false])(
    "keeps verified workspace sync eligibility %s separate from setup",
    async (workspaceSyncAllowed) => {
      window.history.replaceState(null, "", "/");
      const project = { projectId: "atlas", setupAllowed: true };
      fetchMock.mockResolvedValueOnce(
        jsonResponse({ ...MODE_OFF, ...project, workspaceSyncAllowed }),
      );
      await expect(readWhoami()).resolves.toStrictEqual({
        ok: true,
        session: { ...MODE_OFF, workspaceSyncAllowed },
        project,
      });
    },
  );

  it.each([
    ["/", "atlas", true],
    ["/p/atlas/", "atlas", false],
    ["/", null, false],
  ] as const)(
    "binds setup to the verified project at %s",
    async (mount, projectId, setupAllowed) => {
      window.history.replaceState(null, "", mount);
      const project = { projectId, setupAllowed };
      fetchMock.mockResolvedValueOnce(
        jsonResponse({ ...MODE_OFF, ...project }),
      );
      await expect(readWhoami()).resolves.toStrictEqual({
        ok: true,
        session: MODE_OFF,
        project,
      });
    },
  );

  it("rejects a workspace sync grant for a signed-out caller", async () => {
    window.history.replaceState(null, "", "/");
    fetchMock.mockResolvedValueOnce(
      jsonResponse({
        ...SIGNED_OUT,
        projectId: "atlas",
        setupAllowed: false,
        workspaceSyncAllowed: true,
      }),
    );
    await expect(readWhoami()).resolves.toStrictEqual({
      ok: false,
      reason: "malformed",
    });
  });

  it("accepts the retained-account switch only for an eligible off-mode owner", async () => {
    const project = {
      projectId: "atlas",
      setupAllowed: false,
      resumeAllowed: true,
    };
    window.history.replaceState(null, "", "/p/atlas/");
    fetchMock.mockResolvedValueOnce(jsonResponse({ ...MODE_OFF, ...project }));
    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: MODE_OFF,
      project,
    });
    for (const session of [OWNER, ADMIN, USER, SIGNED_OUT]) {
      fetchMock.mockResolvedValueOnce(jsonResponse({ ...session, ...project }));
      await expect(readWhoami()).resolves.toStrictEqual({
        ok: false,
        reason: "malformed",
      });
    }
  });

  it.each([
    { workspaceSyncAllowed: true },
    { projectId: null, setupAllowed: false, workspaceSyncAllowed: true },
    { projectId: "atlas", setupAllowed: true, workspaceSyncAllowed: "true" },
    { resumeAllowed: true },
    { projectId: "atlas", setupAllowed: false, resumeAllowed: false },
    { projectId: "atlas", setupAllowed: false, resumeAllowed: "true" },
    { projectId: "atlas", setupAllowed: true, resumeAllowed: true },
    { projectId: null, setupAllowed: false, resumeAllowed: true },
    { projectId: null, setupAllowed: true },
    { projectId: "atlas" },
    { setupAllowed: true },
    { projectId: 2, setupAllowed: false },
    { projectId: "atlas", setupAllowed: "true" },
    { projectId: "beacon", setupAllowed: true },
    { projectId: "", setupAllowed: true },
  ])("rejects invalid or mismatched workspace metadata %j", async (project) => {
    window.history.replaceState(null, "", "/p/atlas/");
    fetchMock.mockResolvedValueOnce(jsonResponse({ ...MODE_OFF, ...project }));
    await expect(readWhoami()).resolves.toStrictEqual({
      ok: false,
      reason: "malformed",
    });
  });

  it.each([
    ["/", "/v1/auth/whoami"],
    ["/#/sign-in", "/v1/auth/whoami"],
    ["/p/demo-project/", "/p/demo-project/v1/auth/whoami"],
    [
      `/p/demo-project/?chat=chat-1#/reset/${RESET_CODE}`,
      "/p/demo-project/v1/auth/whoami",
    ],
  ])(
    "sends one same-origin, uncached GET from %s to %s",
    async (path, endpoint) => {
      window.history.pushState(null, "", path);
      fetchMock.mockResolvedValueOnce(jsonResponse(SIGNED_OUT));

      await readWhoami();

      expect(fetchMock.mock.calls).toStrictEqual([
        [
          `${window.location.origin}${endpoint}`,
          { ...REQUEST, signal: undefined },
        ],
      ]);
    },
  );

  it.each<[string, string, WhoamiSession]>([
    [
      "multi-user off",
      '{"mode":"off","caller":{"kind":"owner","account":null}}',
      MODE_OFF,
    ],
    [
      "a signed-out browser",
      '{"mode":"on","caller":{"kind":"unauthenticated"}}',
      SIGNED_OUT,
    ],
    [
      "the owner",
      `{"mode":"on","caller":{"kind":"owner","account":{"id":"${OWNER_ID}","username":"Grace.Hopper","role":"admin"}}}`,
      OWNER,
    ],
    [
      "a signed-in admin",
      `{"mode":"on","caller":{"kind":"account","account":{"id":"${ADMIN_ID}","username":"ops_team","role":"admin"}}}`,
      ADMIN,
    ],
    [
      "a signed-in user",
      `{"mode":"on","caller":{"kind":"account","account":{"id":"${USER_ID}","username":"alice","role":"user"}}}`,
      USER,
    ],
  ])("trusts the exact response for %s", async (_name, body, session) => {
    fetchMock.mockResolvedValueOnce(textResponse(body));

    await expect(readWhoami()).resolves.toStrictEqual({ ok: true, session });
  });

  it.each(["Al", "x".repeat(32), "r2.d2-unit_7"])(
    "accepts the server username %s",
    async (username) => {
      fetchMock.mockResolvedValueOnce(
        jsonResponse(signedIn({ ...userAccount, username })),
      );

      await expect(readWhoami()).resolves.toStrictEqual({
        ok: true,
        session: {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: USER_ID, username, role: "user" },
          },
        },
      });
    },
  );

  it.each<[string, string]>([
    ["a one-character name", "a"],
    ["a 33-character name", "a".repeat(33)],
    ["a leading underscore", "_alice"],
    ["an inner space", "al ice"],
    ["surrounding spaces", " alice "],
    ["a non-ASCII letter", "ålice"],
    ["a bidi override", "alice\u202Enimda"],
    ["a trailing newline", "alice\n"],
    ["a lone ellipsis", "…"],
  ])("keeps a server username with %s verbatim", async (_name, username) => {
    fetchMock.mockResolvedValueOnce(
      jsonResponse(signedIn({ ...userAccount, username })),
    );

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: USER_ID, username, role: "user" },
        },
      },
    });
  });

  it.each<[string, string]>([
    ["uppercase hex", USER_ID.toUpperCase()],
    ["31 hex digits", USER_ID.slice(1)],
    ["33 hex digits", `${USER_ID}0`],
    ["surrounding spaces", ` ${WIRE_ID} `],
    ["a lone ellipsis", "…"],
  ])("keeps a server account id with %s verbatim", async (_name, id) => {
    fetchMock.mockResolvedValueOnce(
      jsonResponse(signedIn({ ...userAccount, id })),
    );

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: {
        mode: "on",
        caller: {
          kind: "account",
          account: { id, username: "alice", role: "user" },
        },
      },
    });
  });

  it.each<[string, string, WhoamiSession]>([
    [
      "the owner",
      '{"mode":"on","caller":{"kind":"owner","account":{"id":"acct_42","username":"Ada Lovelace","role":"admin"}}}',
      {
        mode: "on",
        caller: {
          kind: "owner",
          account: { id: "acct_42", username: "Ada Lovelace", role: "admin" },
        },
      },
    ],
    [
      "a signed-in admin",
      '{"mode":"on","caller":{"kind":"account","account":{"id":"acct_42","username":"Ada Lovelace","role":"admin"}}}',
      {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: "acct_42", username: "Ada Lovelace", role: "admin" },
        },
      },
    ],
    [
      "a signed-in user",
      '{"mode":"on","caller":{"kind":"account","account":{"id":"acct_42","username":"Ada Lovelace","role":"user"}}}',
      {
        mode: "on",
        caller: {
          kind: "account",
          account: { id: "acct_42", username: "Ada Lovelace", role: "user" },
        },
      },
    ],
  ])("decodes the Rust wire DTO for %s", async (_name, body, session) => {
    fetchMock.mockResolvedValueOnce(textResponse(body));

    await expect(readWhoami()).resolves.toStrictEqual({ ok: true, session });
  });

  describe.each(["owner", "account"])("for an on/%s caller", (kind) => {
    it("accepts the admin wire account verbatim", async () => {
      fetchMock.mockResolvedValueOnce(jsonResponse(onCaller(kind, wireAdmin)));

      await expect(readWhoami()).resolves.toStrictEqual({
        ok: true,
        session: { mode: "on", caller: { kind, account: wireAdmin } },
      });
    });

    it.each<[string, Record<string, unknown>]>([
      ["the owner role", { ...wireAdmin, role: "owner" }],
      ["a capitalised role", { ...wireAdmin, role: "Admin" }],
      ["an empty role", { ...wireAdmin, role: "" }],
      ["a role list", { ...wireAdmin, role: ["admin"] }],
      ["a missing role", without(wireAdmin, "role")],
      ["an empty id", { ...wireAdmin, id: "" }],
      ["a numeric id", { ...wireAdmin, id: 42 }],
      ["a null id", { ...wireAdmin, id: null }],
      ["an id list", { ...wireAdmin, id: [WIRE_ID] }],
      ["a missing id", without(wireAdmin, "id")],
      ["an empty username", { ...wireAdmin, username: "" }],
      ["a boolean username", { ...wireAdmin, username: true }],
      ["a null username", { ...wireAdmin, username: null }],
      ["a username object", { ...wireAdmin, username: { name: WIRE_NAME } }],
      ["a missing username", without(wireAdmin, "username")],
    ])("rejects %s as malformed with one request", async (_name, account) => {
      fetchMock.mockResolvedValueOnce(jsonResponse(onCaller(kind, account)));

      await expect(readWhoami()).resolves.toStrictEqual({
        ok: false,
        reason: "malformed",
      });
      expect(fetchMock).toHaveBeenCalledOnce();
    });
  });

  it.each<[string, WhoamiResult]>([
    [
      "account",
      {
        ok: true,
        session: { mode: "on", caller: { kind: "account", account: wireUser } },
      },
    ],
    ["owner", { ok: false, reason: "malformed" }],
  ])("decides the user role for an on/%s caller", async (kind, result) => {
    fetchMock.mockResolvedValueOnce(jsonResponse(onCaller(kind, wireUser)));

    await expect(readWhoami()).resolves.toStrictEqual(result);
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("never infers owner authority from account names", async () => {
    const account: WhoamiAccount = {
      id: "owner",
      username: "owner",
      role: "admin",
    };
    fetchMock.mockResolvedValueOnce(jsonResponse(signedIn(account)));

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: { mode: "on", caller: { kind: "account", account } },
    });
  });

  it.each<[string, unknown]>([
    ["null", null],
    ["an array", [MODE_OFF]],
    ["a string", "owner"],
    ["an empty object", {}],
    ["a missing mode", { caller: OWNER.caller }],
    ["an unknown mode", { mode: "enabled", caller: USER.caller }],
    ["a capitalised mode", { mode: "OFF", caller: MODE_OFF.caller }],
    ["a boolean mode", { mode: true, caller: SIGNED_OUT.caller }],
    ["a missing caller", { mode: "off" }],
    ["a null caller", { mode: "off", caller: null }],
    ["a caller list", { mode: "off", caller: [MODE_OFF.caller] }],
    [
      "mode off without the null account",
      { mode: "off", caller: { kind: "owner" } },
    ],
    [
      "mode off with an account",
      { mode: "off", caller: { kind: "owner", account: ownerAccount } },
    ],
    [
      "mode off for a signed-in account",
      { mode: "off", caller: { kind: "account", account: ownerAccount } },
    ],
    [
      "mode off for a signed-out caller",
      { mode: "off", caller: { kind: "unauthenticated" } },
    ],
    [
      "mode off for a signed-out caller with a null account",
      { mode: "off", caller: { kind: "unauthenticated", account: null } },
    ],
    [
      "mode off for an account with a null account",
      { mode: "off", caller: { kind: "account", account: null } },
    ],
    [
      "mode off without a caller kind",
      { mode: "off", caller: { account: null } },
    ],
    [
      "an unknown caller kind",
      { mode: "on", caller: { kind: "admin", account: ownerAccount } },
    ],
    [
      "a missing caller kind",
      { mode: "on", caller: { account: ownerAccount } },
    ],
    [
      "a signed-out caller with an account",
      { mode: "on", caller: { kind: "unauthenticated", account: userAccount } },
    ],
    [
      "a signed-out caller with a null account",
      { mode: "on", caller: { kind: "unauthenticated", account: null } },
    ],
    ["an owner without an account", { mode: "on", caller: { kind: "owner" } }],
    [
      "an owner with a null account",
      { mode: "on", caller: { kind: "owner", account: null } },
    ],
    [
      "an owner with the user role",
      {
        mode: "on",
        caller: { kind: "owner", account: { ...ownerAccount, role: "user" } },
      },
    ],
    [
      "an account without an account",
      { mode: "on", caller: { kind: "account" } },
    ],
    [
      "an account with a null account",
      { mode: "on", caller: { kind: "account", account: null } },
    ],
    ["the owner role", signedIn({ ...userAccount, role: "owner" })],
    ["a capitalised role", signedIn({ ...userAccount, role: "Admin" })],
    ["a role list", signedIn({ ...userAccount, role: ["admin"] })],
    ["a missing role", signedIn(without(userAccount, "role"))],
    ["an empty id", signedIn({ ...userAccount, id: "" })],
    ["a numeric id", signedIn({ ...userAccount, id: 42 })],
    ["a missing id", signedIn(without(userAccount, "id"))],
    ["an empty username", signedIn({ ...userAccount, username: "" })],
    ["a numeric username", signedIn({ ...userAccount, username: 7 })],
    ["a missing username", signedIn(without(userAccount, "username"))],
  ])(
    "rejects %s as malformed without trusting a caller",
    async (_name, body) => {
      fetchMock.mockResolvedValueOnce(jsonResponse(body));

      await expect(readWhoami()).resolves.toStrictEqual({
        ok: false,
        reason: "malformed",
      });
      expect(fetchMock).toHaveBeenCalledOnce();
    },
  );

  it.each([
    ["an empty body", ""],
    ["truncated JSON", '{"mode":"on","caller":{"kind":"owner"'],
    ["an HTML page", "<!doctype html><title>Refact</title>"],
    ["a JavaScript literal", "undefined"],
  ])("reports %s as malformed", async (_name, body) => {
    fetchMock.mockResolvedValueOnce(textResponse(body));

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: false,
      reason: "malformed",
    });
  });

  it.each([
    [203, "multi-user off", MODE_OFF],
    [401, "multi-user off", MODE_OFF],
    [403, "the owner", OWNER],
    [404, "multi-user off", MODE_OFF],
    [404, "the owner", OWNER],
    [500, "the owner", OWNER],
    [503, "multi-user off", MODE_OFF],
  ])(
    "treats HTTP %i as unavailable even when the body claims %s",
    async (status, _claim, session) => {
      fetchMock.mockResolvedValueOnce(jsonResponse(session, status));

      await expect(readWhoami()).resolves.toStrictEqual({
        ok: false,
        reason: "unavailable",
      });
      expect(fetchMock).toHaveBeenCalledOnce();
    },
  );

  it("treats a refused request as unavailable without retrying", async () => {
    fetchMock.mockRejectedValueOnce(new TypeError("Failed to fetch"));

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: false,
      reason: "unavailable",
    });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("treats a body that fails mid-read as unavailable", async () => {
    fetchMock.mockResolvedValueOnce(
      new Response(
        new ReadableStream({
          start(controller) {
            controller.error(new TypeError("network error"));
          },
        }),
        { status: 200 },
      ),
    );

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: false,
      reason: "unavailable",
    });
  });

  it("passes the caller's signal and reports an abort in flight as cancelled", async () => {
    const controller = new AbortController();
    settleOnlyOnAbort();

    const result = readWhoami(controller.signal);
    const [, init] = fetchMock.mock.calls[0];
    expect(init?.signal).toBe(controller.signal);
    controller.abort();

    await expect(result).resolves.toStrictEqual({
      ok: false,
      reason: "cancelled",
    });
  });

  it("reports an already aborted signal as cancelled", async () => {
    const controller = new AbortController();
    controller.abort();
    settleOnlyOnAbort();

    await expect(readWhoami(controller.signal)).resolves.toStrictEqual({
      ok: false,
      reason: "cancelled",
    });
  });

  it("never yields a session once the caller has aborted", async () => {
    const controller = new AbortController();
    fetchMock.mockImplementationOnce(() => {
      controller.abort();
      return Promise.resolve(jsonResponse(OWNER));
    });

    await expect(readWhoami(controller.signal)).resolves.toStrictEqual({
      ok: false,
      reason: "cancelled",
    });
  });

  it("forwards only the public session fields", async () => {
    fetchMock.mockResolvedValueOnce(
      jsonResponse({
        mode: "on",
        caller: {
          kind: "account",
          account: {
            ...userAccount,
            password_hash: "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA",
            email: "alice@example.test",
          },
          token: "session-token",
        },
        server: "refact",
      }),
    );

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: USER,
    });
  });

  it("asks the server every time and stores nothing in the browser", async () => {
    localStorage.clear();
    sessionStorage.clear();
    fetchMock
      .mockResolvedValueOnce(jsonResponse(OWNER))
      .mockResolvedValueOnce(jsonResponse(SIGNED_OUT));

    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: OWNER,
    });
    await expect(readWhoami()).resolves.toStrictEqual({
      ok: true,
      session: SIGNED_OUT,
    });
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(localStorage.length).toBe(0);
    expect(sessionStorage.length).toBe(0);
  });
});

describe("parseWhoami", () => {
  it("does not trust inherited fields", () => {
    const off = { caller: { kind: "owner", account: null } };
    Object.setPrototypeOf(off, { mode: "off" });
    const account = { id: USER_ID, username: "alice" };
    Object.setPrototypeOf(account, { role: "admin" });

    expect(parseWhoami(off)).toBeNull();
    expect(parseWhoami(signedIn(account))).toBeNull();
  });
});
