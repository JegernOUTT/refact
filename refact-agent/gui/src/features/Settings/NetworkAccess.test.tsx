import { http, HttpResponse } from "msw";
import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EngineStatusChip } from "../../components/ConnectionStatus/EngineStatusChip";
import { resolveEngineBaseUrl } from "../../services/refact/apiUrl";
import { server } from "../../utils/mockServer";
import { fireEvent, render, screen, waitFor } from "../../utils/test-utils";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { GeneralSettingsSection } from "./GeneralSettingsSection";
import { NetworkAccess } from "./NetworkAccess";
import type { NetworkStatus } from "./useNetworkAccess";

const act = rtlAct as typeof DomAct;
const endpoint = `${window.location.origin}/_refact/network`;
const browser = {
  host: "web" as const,
  engineServed: true,
  apiKey: "not-for-host-settings",
  lspPort: 8001,
  themeProps: { appearance: "dark" as const },
};
const active: NetworkStatus = {
  kind: "standalone",
  enabled: true,
  remote: true,
  mdns: false,
  url: "https://refact.local:8443/",
  local_url: "http://127.0.0.1:8001/",
  ca_url: "http://127.0.0.1:8001/_refact/ca.crt",
  fingerprint: "ab".repeat(32),
  expires_at_ms: 2_000_000_000_000,
  devices: [],
  pending: [],
};
const privateLink = "https://refact.local:8443/_refact/pair#one-use-only";
const device = { id: "phone-1", name: "My phone" };
const button = (name: string) => screen.getByRole("button", { name });
const toggle = (name: string) => screen.getByRole("switch", { name });
const mount = () =>
  render(<NetworkAccess legacy={<p>Legacy LAN</p>} />, {
    preloadedState: { config: browser },
  });
const page = window.location.href;
const { happyDOM } = window as unknown as {
  happyDOM: { setURL(url: string): void };
};

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  happyDOM.setURL(page);
});

describe("Network access", () => {
  it("uses the direct host root from General settings and applies HTTPS, LAN and discovery changes immediately", async () => {
    window.history.replaceState(null, "", "/p/atlas/");
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const requests: Request[] = [];
    const bodies: unknown[] = [];
    server.use(
      http.get(endpoint, ({ request }) => {
        requests.push(request);
        return HttpResponse.json({
          ...active,
          enabled: false,
          remote: false,
          url: null,
          ca_url: null,
          fingerprint: null,
        });
      }),
      http.post(endpoint, async ({ request }) => {
        requests.push(request);
        const body = (await request.json()) as Pick<
          NetworkStatus,
          "enabled" | "remote" | "mdns"
        >;
        bodies.push(body);
        return HttpResponse.json({ ...active, ...body });
      }),
    );
    const { user } = render(<GeneralSettingsSection />, {
      preloadedState: { config: browser },
    });
    const https = await screen.findByRole("switch", { name: "HTTPS" });
    expect(
      screen.getByRole("heading", { name: "Network access" }),
    ).toBeVisible();
    const remote = toggle("Remote access");
    const mdns = toggle("mDNS discovery");
    expect(remote).toBeDisabled();
    expect(mdns).toBeDisabled();
    await user.click(https);
    await waitFor(() => expect(remote).toBeEnabled());
    expect(mdns).toBeDisabled();
    expect(screen.queryByText("Create pairing link")).toBeNull();
    await user.click(remote);
    await waitFor(() => expect(mdns).toBeEnabled());
    expect(mdns).toBeChecked();
    await user.click(mdns);
    await waitFor(() => expect(mdns).not.toBeChecked());
    expect(remote).toBeChecked();
    await user.click(remote);
    await waitFor(() => expect(remote).not.toBeChecked());
    expect(mdns).toBeDisabled();
    await user.click(remote);
    await waitFor(() => expect(mdns).toBeChecked());
    await user.click(https);
    await waitFor(() => expect(https).not.toBeChecked());
    expect(remote).toBeDisabled();
    expect(bodies).toEqual([
      { action: "configure", enabled: true, remote: false, mdns: false },
      { action: "configure", enabled: true, remote: true, mdns: true },
      { action: "discovery", mdns: false },
      { action: "configure", enabled: true, remote: false, mdns: false },
      { action: "configure", enabled: true, remote: true, mdns: true },
      { action: "configure", enabled: false, remote: false, mdns: false },
    ]);
    expect(requests).toHaveLength(7);
    const networkCalls = fetchSpy.mock.calls.filter(
      ([url]) => url === endpoint,
    );
    expect(networkCalls).toHaveLength(requests.length);
    for (const [, options] of networkCalls) {
      expect(options?.cache).toBe("no-store");
      expect(options?.mode).toBe("same-origin");
    }
    for (const request of requests) {
      expect(request.credentials).toBe("same-origin");
      expect(request.redirect).toBe("error");
      expect(request.headers.has("authorization")).toBe(false);
      if (request.method === "POST") {
        expect(request.headers.get("x-refact-network")).toBe("1");
        expect(request.headers.get("content-type")).toBe("application/json");
      }
    }
  });

  it("updates the toolbar project link on read and HTTPS shutdown without changing the API base", async () => {
    window.history.replaceState(null, "", "/p/atlas/?token=private#/settings");
    const status = { ...active, kind: "daemon" };
    server.use(
      http.get(endpoint, () => HttpResponse.json(status)),
      http.post(endpoint, () =>
        HttpResponse.json({
          ...status,
          enabled: false,
          remote: false,
          url: null,
          ca_url: null,
          fingerprint: null,
        }),
      ),
    );
    const { user, store } = render(
      <>
        <EngineStatusChip />
        <NetworkAccess />
      </>,
      {
        preloadedState: {
          config: { ...browser, browserUrl: "https://stale.local/p/atlas" },
        },
      },
    );
    const chip = button("Engine status");
    await waitFor(() =>
      expect(chip).toHaveTextContent("refact.local:8443/p/atlas"),
    );
    expect(store.getState().config.browserUrl).toBe(
      "https://refact.local:8443/p/atlas",
    );
    await user.click(toggle("HTTPS"));
    await waitFor(() =>
      expect(chip).toHaveTextContent("127.0.0.1:8001/p/atlas"),
    );
    await user.click(chip);
    const local = "http://127.0.0.1:8001/p/atlas";
    expect(await screen.findByLabelText(`Engine URL ${local}`)).toHaveAttribute(
      "href",
      local,
    );
    expect(resolveEngineBaseUrl(store.getState().config)).toBe("");
  });

  it("warns if discovery failed while remote HTTPS works and lets the owner retry only discovery", async () => {
    const posts: unknown[] = [];
    server.use(
      http.get(endpoint, () => HttpResponse.json({ ...active, remote: false })),
      http.post(endpoint, async ({ request }) => {
        posts.push(await request.json());
        return HttpResponse.json({ ...active, mdns: posts.length > 1 });
      }),
    );
    const { user } = mount();
    await user.click(
      await screen.findByRole("switch", { name: "Remote access" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "mDNS discovery could not start",
    );
    expect(toggle("Remote access")).toBeChecked();
    expect(button("Create pairing link")).toBeEnabled();
    const discovery = toggle("mDNS discovery");
    expect(discovery).not.toBeChecked();
    await user.click(discovery);
    await waitFor(() => expect(discovery).toBeChecked());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(posts).toEqual([
      { action: "configure", enabled: true, remote: true, mdns: true },
      { action: "discovery", mdns: true },
    ]);
  });

  it("guides CA verification, keeps the invitation private, and only approves a matching code before revocation", async () => {
    const posts: unknown[] = [];
    let status = active;
    server.use(
      http.get(endpoint, () => HttpResponse.json(status)),
      http.post(endpoint, async ({ request }) => {
        const body = (await request.json()) as { action: string };
        posts.push(body);
        if (body.action === "pair")
          return HttpResponse.json({
            url: privateLink,
            expires_at_ms: Date.now() + 60_000,
          });
        status =
          body.action === "approve"
            ? {
                ...active,
                devices: [
                  { ...device, paired_at_ms: Date.now(), last_seen_ms: null },
                ],
              }
            : active;
        return HttpResponse.json(status);
      }),
    );
    const { user, store } = mount();
    expect(
      await screen.findByRole("link", { name: "Download public CA" }),
    ).toHaveAttribute("href", active.ca_url);
    expect(
      screen.getByText(/SHA-256 fingerprint.*trusted channel/),
    ).toBeVisible();
    await user.click(button("Copy fingerprint"));
    expect(await navigator.clipboard.readText()).toBe(active.fingerprint);
    await user.click(button("Copy HTTPS link"));
    expect(await navigator.clipboard.readText()).toBe(active.url);
    await user.click(button("Show link QR code"));
    expect(
      await screen.findByRole("img", { name: "HTTPS link QR code" }),
    ).toBeVisible();
    await user.click(button("Hide link QR code"));
    expect(
      screen.queryByRole("img", { name: "HTTPS link QR code" }),
    ).toBeNull();
    await user.click(button("Create pairing link"));
    const qr = await screen.findByRole("img", {
      name: "Private pairing QR code",
    });
    expect(qr.querySelector("svg")).not.toBeNull();
    expect(screen.getByLabelText("Private pairing link")).toHaveValue(
      privateLink,
    );
    expect(document.querySelector('a[href*="one-use-only"]')).toBeNull();
    expect(JSON.stringify(store.getState())).not.toContain("one-use-only");
    await user.click(button("Copy pairing link"));
    expect(await navigator.clipboard.readText()).toBe(privateLink);

    const pending = {
      ...device,
      code: "002341",
      expires_at_ms: Date.now() + 60_000,
    };
    status = { ...active, pending: [pending] };
    await user.click(button("Refresh network access"));
    expect(await screen.findByText(pending.code)).toBeVisible();
    expect(JSON.stringify(store.getState())).not.toContain(pending.code);
    expect(screen.queryByDisplayValue(privateLink)).toBeNull();
    expect(qr).not.toBeInTheDocument();
    expect(
      screen.getByText(/full owner access.*tools.*commands/),
    ).toBeVisible();
    expect(button("Approve")).toBeDisabled();
    await user.click(screen.getByRole("checkbox", { name: /code matches/ }));
    expect(button("Approve")).toBeEnabled();
    status = { ...active, pending: [{ ...pending, code: "123450" }] };
    await user.click(button("Refresh network access"));
    await screen.findByText("123450");
    expect(button("Approve")).toBeDisabled();
    await user.click(screen.getByRole("checkbox", { name: /code matches/ }));
    await user.click(button("Approve"));
    await user.click(
      await screen.findByRole("button", { name: "Revoke My phone" }),
    );
    expect(posts).toEqual([
      { action: "pair" },
      { action: "approve", id: device.id, code: "123450" },
    ]);
    await user.click(button("Confirm revoke"));
    await screen.findByText("No devices paired.");
    expect(posts[2]).toEqual({ action: "revoke", id: device.id });
  });

  it("refreshes active invitations automatically and rejects unexpected requests without the code", async () => {
    let claimed = false;
    const posts: unknown[] = [];
    server.use(
      http.get(endpoint, () =>
        HttpResponse.json(
          claimed
            ? {
                ...active,
                pending: [
                  {
                    ...device,
                    code: "902010",
                    expires_at_ms: Date.now() + 60_000,
                  },
                ],
              }
            : active,
        ),
      ),
      http.post(endpoint, async ({ request }) => {
        posts.push(await request.json());
        if (posts.length === 1) {
          claimed = true;
          return HttpResponse.json({
            url: privateLink,
            expires_at_ms: Date.now() + 60_000,
          });
        }
        return HttpResponse.json(active);
      }),
    );
    const { user, unmount } = mount();
    await screen.findByText("Create pairing link");
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    await user.click(button("Create pairing link"));
    await screen.findByDisplayValue(privateLink);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    await screen.findByText("902010");
    await user.click(button("Reject"));
    await screen.findByText("Create pairing link");
    expect(posts).toEqual([
      { action: "pair" },
      { action: "reject", id: device.id },
    ]);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("expires the invitation even when the network request is still pending", async () => {
    let finish: (() => void) | undefined;
    server.use(
      http.get(endpoint, () => HttpResponse.json(active)),
      http.post(endpoint, () =>
        HttpResponse.json({
          url: privateLink,
          expires_at_ms: Date.now() + 5000,
        }),
      ),
    );
    const view = mount();
    await screen.findByText("Create pairing link");
    vi.useFakeTimers();
    try {
      fireEvent.click(button("Create pairing link"));
      await vi.waitFor(() =>
        expect(screen.getByDisplayValue(privateLink)).toBeVisible(),
      );
      server.use(
        http.get(endpoint, async () => {
          await new Promise<void>((resolve) => {
            finish = resolve;
          });
          return HttpResponse.json(active);
        }),
      );
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5200);
      });
      expect(finish).toBeDefined();
      expect(screen.getByText("Invitation expired.")).toBeVisible();
      expect(screen.queryByDisplayValue(privateLink)).toBeNull();
      expect(screen.queryByRole("img")).toBeNull();
    } finally {
      view.unmount();
      finish?.();
    }
  });

  it("blocks overlapping writes and aborts an unfinished pairing on unmount", async () => {
    let finish: (() => void) | undefined;
    let requestSignal: AbortSignal | undefined;
    server.use(
      http.get(endpoint, () => HttpResponse.json(active)),
      http.post(endpoint, async ({ request }) => {
        requestSignal = request.signal;
        await new Promise<void>((resolve) => {
          finish = resolve;
        });
        return HttpResponse.json({
          url: privateLink,
          expires_at_ms: Date.now() + 60_000,
        });
      }),
    );
    const view = mount();
    try {
      await view.user.click(
        await screen.findByRole("button", { name: "Create pairing link" }),
      );
      await waitFor(() => expect(finish).toBeDefined());
      expect(toggle("HTTPS")).toBeDisabled();
      expect(button("Create pairing link")).toBeDisabled();
      expect(button("Refresh network access")).toBeDisabled();
      view.unmount();
      expect(requestSignal?.aborted).toBe(true);
    } finally {
      finish?.();
    }
    mount();
    expect(await screen.findByText("Create pairing link")).toBeVisible();
    expect(screen.queryByDisplayValue(privateLink)).toBeNull();
  });

  it("does not allow a late background read to restore remote access after a local change", async () => {
    let finish: ((response: Response) => void) | undefined;
    let readSignal: AbortSignal | null | undefined;
    vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(Response.json(active))
      .mockImplementationOnce((_url, options) => {
        readSignal = options?.signal;
        return new Promise<Response>((resolve) => {
          finish = resolve;
        });
      })
      .mockResolvedValueOnce(Response.json({ ...active, remote: false }));
    const { user } = mount();
    await screen.findByText("Create pairing link");
    fireEvent.focus(window);
    try {
      expect(finish).toBeDefined();
      await user.click(toggle("Remote access"));
      await waitFor(() => expect(toggle("Remote access")).not.toBeChecked());
      expect(readSignal?.aborted).toBe(true);
    } finally {
      await act(async () => {
        finish?.(Response.json(active));
        await Promise.resolve();
      });
    }
    expect(screen.queryByText("Create pairing link")).toBeNull();
    expect(toggle("Remote access")).not.toBeChecked();
  });

  it("shows a trusted local recovery link when the current tab uses HTTPS", async () => {
    happyDOM.setURL("https://localhost:8443/");
    server.use(
      http.get("https://localhost:8443/_refact/network", () =>
        HttpResponse.json(active),
      ),
      http.post("https://localhost:8443/_refact/network", () =>
        HttpResponse.json({
          ...active,
          enabled: false,
          remote: false,
          url: null,
          fingerprint: null,
          ca_url: null,
        }),
      ),
    );
    const { user } = mount();
    expect(
      await screen.findByRole("link", { name: active.local_url }),
    ).toHaveAttribute("href", active.local_url);
    await user.click(toggle("HTTPS"));
    expect(await screen.findByText(/HTTPS is off/)).toBeVisible();
    expect(screen.getByRole("link", { name: active.local_url })).toBeVisible();
    expect(screen.queryByText("Copy fingerprint")).toBeNull();
  });

  it("uses the legacy editor only on a missing endpoint, never on an access denial", async () => {
    server.use(
      http.get(endpoint, () => new HttpResponse(null, { status: 404 })),
    );
    const first = mount();
    expect(await screen.findByText("Legacy LAN")).toBeVisible();
    first.unmount();
    server.use(
      http.get(endpoint, () =>
        HttpResponse.json({ error: "not allowed" }, { status: 403 }),
      ),
    );
    mount();
    expect(await screen.findByText("Manage on the host")).toBeVisible();
    expect(screen.queryByText("Legacy LAN")).toBeNull();
    expect(screen.queryByRole("switch")).toBeNull();
  });

  it("never probes the host from an IDE, a non-owner session or a remote URL", () => {
    const called = vi.spyOn(globalThis, "fetch");
    const ide = render(<NetworkAccess />, {
      preloadedState: { config: { ...browser, host: "vscode" } },
    });
    expect(screen.queryByText("Network access")).toBeNull();
    ide.unmount();
    const admin = render(
      provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: "1", role: "admin", username: "admin" },
          },
        },
        <NetworkAccess />,
      ),
      { preloadedState: { config: browser } },
    );
    expect(screen.queryByText("Network access")).toBeNull();
    admin.unmount();
    happyDOM.setURL("https://host.example/p/atlas/");
    mount();
    expect(screen.getByText("Manage on the host")).toBeVisible();
    expect(screen.queryByText("Legacy LAN")).toBeNull();
    expect(called).not.toHaveBeenCalled();
  });

  it("surfaces backend errors, allows refresh and refuses an invitation from another origin", async () => {
    server.use(
      http.get(endpoint, () => HttpResponse.json(active)),
      http.post(endpoint, () =>
        HttpResponse.json({ error: "Discovery unavailable" }, { status: 409 }),
      ),
    );
    const { user } = mount();
    await user.click(
      await screen.findByRole("switch", { name: "mDNS discovery" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Discovery unavailable",
    );
    expect(screen.queryByText("Legacy LAN")).toBeNull();
    await user.click(button("Refresh network access"));
    await screen.findByText("Create pairing link");
    server.use(
      http.post(endpoint, () =>
        HttpResponse.json({
          url: "https://elsewhere.example/_refact/pair#secret",
          expires_at_ms: Date.now() + 60_000,
        }),
      ),
    );
    await user.click(button("Create pairing link"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Could not verify network settings",
    );
    expect(screen.queryByLabelText("Private pairing link")).toBeNull();
  });
});
