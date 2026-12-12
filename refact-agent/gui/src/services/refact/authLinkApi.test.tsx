import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AuthGate } from "../../features/Auth/AuthGate";
import { loadInvite, loadReset } from "./authLinkApi";

const initialHref = window.location.href;
const fetchMock = vi.fn<typeof fetch>();
const code = "v1.A_b-9~z";
const invite = {
  status: "ready",
  role: "admin",
  inviter: "Ada Lovelace",
  usesLeft: 2,
  expiresInSeconds: 0,
};
const reset = { status: "ready", account: "Grace Hopper" };

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function openLink(kind: "invite" | "reset", path = "/") {
  window.history.replaceState(null, "", `${path}?chat=old#/${kind}/${code}`);
  fetchMock.mockResolvedValueOnce(
    json({ mode: "on", caller: { kind: "unauthenticated" } }),
  );
  return render(
    <AuthGate loadInvite={loadInvite} loadReset={loadReset}>
      Workspace
    </AuthGate>,
  );
}

beforeEach(() => {
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", initialHref);
});

describe.each([
  {
    kind: "invite",
    load: loadInvite,
    ready: invite,
    formName: "Join Refact",
    unavailable: "This invite link can't be used",
  },
  {
    kind: "reset",
    load: loadReset,
    ready: reset,
    formName: "Choose a new password",
    unavailable: "Reset link unavailable",
  },
] as const)("$kind link", ({ kind, load, ready, formName, unavailable }) => {
  it.each(["/", "/p/demo-project/"])(
    "checks the exact code from %s and opens the native form",
    async (path) => {
      openLink(kind, path);
      fetchMock.mockResolvedValueOnce(json(ready));

      const form = await screen.findByRole("form", { name: formName });
      const action = `v1/auth/${kind}/${code}`;
      const base = `${window.location.origin}${path}`;
      expect(fetchMock).toHaveBeenCalledTimes(2);
      expect(fetchMock.mock.calls[0][0]).toBe(`${base}v1/auth/whoami`);
      const signal = fetchMock.mock.calls[1][1]?.signal;
      expect(signal).toBeInstanceOf(AbortSignal);
      expect(fetchMock.mock.calls[1]).toStrictEqual([
        `${base}${action}`,
        {
          method: "GET",
          mode: "same-origin",
          credentials: "same-origin",
          cache: "no-store",
          redirect: "error",
          signal,
        },
      ]);
      expect(form).toHaveAttribute("method", "post");
      expect(form).toHaveAttribute("action", action);
      expect(form).toHaveProperty("action", `${base}${action}`);
      expect(screen.queryByText("Workspace")).not.toBeInTheDocument();
      if (kind === "invite") {
        expect(screen.getByRole("main")).toHaveTextContent(
          "Ada Lovelace invited you as an Admin.",
        );
        expect(screen.getByRole("main")).toHaveTextContent(
          "This link can be used 2 more times and expires in less than a minute.",
        );
      } else {
        expect(screen.getByRole("main")).toHaveTextContent("for Grace Hopper");
      }
    },
  );

  it.each([200, 404, 410])("shows unavailable for HTTP %i", async (status) => {
    openLink(kind);
    fetchMock.mockResolvedValueOnce(
      status === 200 ? json({ status: "unavailable" }) : json(ready, status),
    );
    await screen.findByRole("heading", { name: unavailable });
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Try again" }),
    ).not.toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("offers an explicit retry for failed checks without exposing the failure", async () => {
    const user = userEvent.setup();
    openLink(kind);
    fetchMock
      .mockResolvedValueOnce(json(ready, 503))
      .mockResolvedValueOnce(json({ status: "broken", detail: code }))
      .mockResolvedValueOnce(json(ready));

    for (const count of [2, 3]) {
      const retry = await screen.findByRole("button", { name: "Try again" });
      expect(screen.getByRole("alert")).toHaveTextContent(
        `Couldn't check your ${kind} link`,
      );
      expect(document.body).not.toHaveTextContent(code);
      expect(screen.queryByRole("form")).not.toBeInTheDocument();
      expect(fetchMock).toHaveBeenCalledTimes(count);
      await user.click(retry);
    }
    await screen.findByRole("form", { name: formName });
    expect(fetchMock.mock.calls.slice(1).map(([url]) => url)).toEqual(
      Array(3).fill(`${window.location.origin}/v1/auth/${kind}/${code}`),
    );
  });

  it("aborts the active request when the gate unmounts", async () => {
    const view = openLink(kind);
    fetchMock.mockImplementationOnce(
      (_url, init) =>
        new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () =>
            reject(new Error("aborted")),
          );
        }),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    const signal = fetchMock.mock.calls[1][1]?.signal;
    expect(signal?.aborted).toBe(false);
    view.unmount();
    expect(signal?.aborted).toBe(true);
  });

  it("forwards the caller's signal and rejects a late response after cancellation", async () => {
    const controller = new AbortController();
    fetchMock.mockResolvedValueOnce(json(ready));
    const result = load(code, controller.signal);
    expect(fetchMock.mock.calls[0][1]?.signal).toBe(controller.signal);
    controller.abort();
    await expect(result).rejects.toThrow("Could not check link");
    await expect(load(code, controller.signal)).rejects.toThrow(
      "Could not check link",
    );
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each(["", ".", "..", "a/b", "a%2Fb", "a?b", "a#b"])(
    "rejects invalid code %j before fetching",
    async (invalid) => {
      await expect(load(invalid, new AbortController().signal)).rejects.toThrow(
        "Could not check link",
      );
      expect(fetchMock).not.toHaveBeenCalled();
    },
  );

  it("drops extra fields and rejects mismatched code echoes", async () => {
    const { signal } = new AbortController();
    fetchMock
      .mockResolvedValueOnce(json({ ...ready, code, private: "hidden" }))
      .mockResolvedValueOnce(json({ ...ready, code: "other" }));
    await expect(load(code, signal)).resolves.toStrictEqual(ready);
    await expect(load(code, signal)).rejects.toThrow("Could not check link");
  });

  it("rejects network, HTTP and JSON errors with the same generic message", async () => {
    const { signal } = new AbortController();
    fetchMock
      .mockRejectedValueOnce(new Error(`Failed: v1/auth/${kind}/${code}`))
      .mockResolvedValueOnce(json(ready, 201))
      .mockResolvedValueOnce(new Response(`not JSON: ${code}`));
    for (let attempt = 0; attempt < 3; attempt++) {
      await expect(load(code, signal)).rejects.toThrow(
        /^Could not check link$/,
      );
    }
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });
});

it("keeps only the optional fields belonging to each link status", async () => {
  const { signal } = new AbortController();
  const user = { status: "ready", role: "user" };
  const unavailable = { status: "unavailable" };
  fetchMock
    .mockResolvedValueOnce(json(user))
    .mockResolvedValueOnce(json({ status: "ready" }))
    .mockResolvedValueOnce(json({ ...invite, ...unavailable }))
    .mockResolvedValueOnce(json({ ...reset, ...unavailable }));
  await expect(loadInvite(code, signal)).resolves.toStrictEqual(user);
  await expect(loadReset(code, signal)).resolves.toStrictEqual({
    status: "ready",
  });
  await expect(loadInvite(code, signal)).resolves.toStrictEqual({
    ...unavailable,
    inviter: invite.inviter,
  });
  await expect(loadReset(code, signal)).resolves.toStrictEqual(unavailable);
});

it.each([
  { status: "ready" },
  { ...invite, role: "owner" },
  { ...invite, inviter: "" },
  { status: "unavailable", inviter: 1 },
  { ...invite, usesLeft: 0 },
  { ...invite, usesLeft: 1.5 },
  { ...invite, usesLeft: Number.MAX_SAFE_INTEGER + 1 },
  { ...invite, expiresInSeconds: -1 },
  { ...invite, expiresInSeconds: "60" },
])("rejects malformed invite facts %j", async (value) => {
  fetchMock.mockResolvedValueOnce(json(value));
  await expect(loadInvite(code, new AbortController().signal)).rejects.toThrow(
    "Could not check link",
  );
});

it.each([null, [], {}, { ...reset, account: "" }, { ...reset, account: {} }])(
  "rejects malformed reset facts %j",
  async (value) => {
    fetchMock.mockResolvedValueOnce(json(value));
    await expect(loadReset(code, new AbortController().signal)).rejects.toThrow(
      "Could not check link",
    );
  },
);
