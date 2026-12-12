import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { usersApi } from "./usersApi";

const initialHref = window.location.href;
const origin = window.location.origin;
const project = { projectId: "atlas", mount: "/p/atlas/" };
const request = {
  projectId: "atlas",
  uses: 10,
  expiry: "1d",
  role: "user",
  access: { mode: "selected", keys: ["task:roadmap"] },
} as const;
const account = {
  id: "member_1",
  username: "Ada",
  role: "user",
  owner: false,
  access: null,
  lastActiveAt: null,
  capabilities: {
    changeRole: true,
    manageAccess: true,
    resetPassword: false,
    remove: true,
    signOutEverywhere: false,
  },
};
const invitation = {
  id: "invite_1",
  role: "user",
  access: null,
  uses: null,
  expiresAt: null,
};
const choice = {
  key: "chat:demo",
  title: "Demo",
  smallName: "short",
  topic: "Build",
  ownerAccountId: "member_1",
};
const entry = {
  accountId: "member_1",
  grant: { mode: "selected", keys: ["chat:demo"] },
};
const fetchMock = vi.fn<typeof fetch>();
const expiresAt = 2_000_000_000_000;
const marker = "private-marker";

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), { status });
}

beforeEach(() => {
  window.history.replaceState(null, "", `${project.mount}?old=1#/previous`);
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

function setup() {
  const controller = new AbortController();
  return { api: usersApi(project, controller.signal), controller };
}

describe("usersApi", () => {
  it("loads only public fields, preserving null facts and exact grants", async () => {
    fetchMock
      .mockResolvedValueOnce(
        json({ accounts: [{ ...account, extra: marker }] }),
      )
      .mockResolvedValueOnce(
        json({ invites: [{ ...invitation, code: marker }] }),
      )
      .mockResolvedValueOnce(
        json({ choices: [{ ...choice, extra: marker }], grants: [entry] }),
      );
    const { api, controller } = setup();
    expect(await api.load()).toEqual({
      accounts: [account],
      invites: [invitation],
      choices: [choice],
      grants: [entry],
    });
    expect(fetchMock.mock.calls.map(([url]) => url)).toEqual(
      ["users", "users/invites", "access/users"].map(
        (path) => `${origin}/p/atlas/v1/${path}`,
      ),
    );
    for (const [, init] of fetchMock.mock.calls) {
      expect(init).toEqual({
        method: "GET",
        credentials: "same-origin",
        mode: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal: controller.signal,
      });
    }
  });

  it.each([
    [
      { accounts: [{ ...account, capabilities: {} }] },
      { invites: [] },
      { choices: [], grants: [] },
    ],
    [
      { accounts: [account, account] },
      { invites: [] },
      { choices: [], grants: [] },
    ],
    [
      { accounts: [{ ...account, pending: "no" }] },
      { invites: [] },
      { choices: [], grants: [] },
    ],
    [
      { accounts: [] },
      { invites: [{ ...invitation, expiresAt: "later" }] },
      { choices: [], grants: [] },
    ],
    [
      { accounts: [] },
      { invites: [invitation, invitation] },
      { choices: [], grants: [] },
    ],
    [{ accounts: [] }, { invites: [] }, { choices: [] }],
    [
      { accounts: [] },
      { invites: [] },
      { choices: [choice, choice], grants: [] },
    ],
    [
      { accounts: [] },
      { invites: [] },
      { choices: [{ ...choice, key: "file:any" }], grants: [] },
    ],
    [
      { accounts: [] },
      { invites: [] },
      { choices: [], grants: [entry, entry] },
    ],
    [
      { accounts: [] },
      { invites: [] },
      {
        choices: [],
        grants: [{ ...entry, grant: { mode: "selected", keys: ["chat:"] } }],
      },
    ],
  ])(
    "rejects incomplete, ambiguous or malformed snapshots %#",
    async (people, links, access) => {
      for (const part of [people, links, access])
        fetchMock.mockResolvedValueOnce(json(part));
      await expect(setup().api.load()).rejects.toThrow("Users request failed");
    },
  );

  it.each(["/", project.mount])(
    "issues links at %s without reusing query, hash or response URLs",
    async (mount) => {
      window.history.replaceState(null, "", `${mount}?old=1#previous`);
      const controller = new AbortController();
      const api = usersApi({ ...project, mount }, controller.signal);
      const code = "a.b_9~-";
      fetchMock
        .mockResolvedValueOnce(json({ id: "issued", code }, 201))
        .mockResolvedValueOnce(json({ code, expiresAt }, 201));
      expect(await api.createInvite(request)).toEqual({
        id: "issued",
        url: `${origin}${mount}#/invite/${code}`,
      });
      expect(await api.resetLink(account.id)).toEqual({
        url: `${origin}${mount}#/reset/${code}`,
        expiresAt,
      });
      const options = {
        method: "POST",
        credentials: "same-origin",
        mode: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal: controller.signal,
      };
      expect(fetchMock.mock.calls).toEqual([
        [
          `${origin}${mount}v1/users/invites`,
          {
            ...options,
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(request),
          },
        ],
        [`${origin}${mount}v1/users/member_1/reset-link`, options],
      ]);
      expect(window.location.hash).toBe("#previous");
    },
  );

  it.each(["", ".", "..", "abc/def", "a%2Fb", "abc?x", "abc#x", " bad "])(
    "refuses invalid one-time codes %s",
    async (code) => {
      const { api } = setup();
      fetchMock
        .mockResolvedValueOnce(json({ id: "test", code }, 201))
        .mockResolvedValueOnce(json({ code, expiresAt }, 201));
      await expect(api.createInvite(request)).rejects.toThrow(
        "Users request failed",
      );
      await expect(api.resetLink(account.id)).rejects.toThrow(
        "Users request failed",
      );
    },
  );

  it("requires exact create and mutation statuses and refuses untrusted response data without diagnostics", async () => {
    const { api } = setup();
    fetchMock
      .mockResolvedValueOnce(json({ id: "new", code: marker }, 200))
      .mockResolvedValueOnce(json({ code: marker, expiresAt: -1 }, 201))
      .mockResolvedValueOnce(json({ message: marker }, 403))
      .mockResolvedValueOnce(new Response(marker, { status: 200 }))
      .mockRejectedValueOnce(new Error(marker));
    for (const send of [
      () => api.createInvite(request),
      () => api.resetLink(account.id),
      () => api.disable(),
      () => api.remove(account.id),
      () => api.signOutEverywhere(account.id),
    ]) {
      await expect(send()).rejects.toEqual(new Error("Users request failed"));
    }
  });

  it("does not let a payload choose a project or escape a route and rejects before fetch", async () => {
    const { api } = setup();
    await expect(
      api.createInvite({ ...request, projectId: "other" }),
    ).rejects.toThrow();
    await expect(
      api.saveAccess({
        accountId: "user",
        projectId: "other",
        grant: { mode: "everything" },
      }),
    ).rejects.toThrow();
    for (const target of ["", ".", "..", "../me", "%2F", "a?b", "x#y"]) {
      await expect(api.remove(target)).rejects.toThrow();
      await expect(api.revokeInvite(target)).rejects.toThrow();
    }
    await expect(
      usersApi(
        { ...project, projectId: "other" },
        new AbortController().signal,
      ).load(),
    ).rejects.toThrow();
    window.history.replaceState(null, "", "/p/other/");
    await expect(api.disable()).rejects.toThrow();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("rechecks cancellation while reading the response and before any new request", async () => {
    const { api, controller } = setup();
    const response = json({ code: marker, expiresAt }, 201);
    vi.spyOn(response, "json").mockImplementation(() => {
      controller.abort();
      return Promise.resolve({ code: marker, expiresAt });
    });
    fetchMock.mockResolvedValueOnce(response);
    await expect(api.resetLink(account.id)).rejects.toThrow(
      "Users request failed",
    );
    await expect(api.createInvite(request)).rejects.toThrow(
      "Users request failed",
    );
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("refuses late results when the trusted pathname changes during fetch", async () => {
    const { api } = setup();
    fetchMock.mockResolvedValueOnce(json({ id: "new", code: marker }, 201));
    const issued = api.createInvite(request);
    window.history.replaceState(null, "", "/p/other/");
    await expect(issued).rejects.toEqual(new Error("Users request failed"));
  });
});
