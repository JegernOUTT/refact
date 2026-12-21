import { useCallback, useEffect, useRef, useState } from "react";
import { z } from "zod";

const isLoopback = (hostname: string) =>
  hostname === "localhost" ||
  hostname === "[::1]" ||
  /^127(?:\.\d{1,3}){3}$/.test(hostname);

export function isLocalBrowser() {
  const { hostname, protocol } = window.location;
  return (
    window.top === window &&
    typeof window.acquireVsCodeApi !== "function" &&
    typeof window.postIntellijMessage !== "function" &&
    typeof window.refactIntellijBusBootstrapV1 !== "function" &&
    new URLSearchParams(window.location.search).get("refact_ide_bus") !== "1" &&
    (protocol === "http:" || protocol === "https:") &&
    isLoopback(hostname)
  );
}

const address = z
  .string()
  .url()
  .refine((value) => {
    const url = new URL(value);
    return !url.username && !url.password && !url.hash && !url.search;
  });
const localAddress = address.refine((value) => {
  const url = new URL(value);
  return url.protocol === "http:" && isLoopback(url.hostname);
});
const statusSchema = z.object({
  kind: z.enum(["daemon", "standalone"]),
  enabled: z.boolean(),
  remote: z.boolean(),
  mdns: z.boolean(),
  url: address
    .refine((value) => new URL(value).protocol === "https:")
    .nullable(),
  local_url: localAddress,
  ca_url: localAddress.nullable(),
  fingerprint: z
    .string()
    .regex(/^[0-9a-f]{64}$/i)
    .nullable(),
  expires_at_ms: z.number().nullable(),
  devices: z.array(
    z.object({
      id: z.string(),
      name: z.string(),
      paired_at_ms: z.number(),
      last_seen_ms: z.number().nullable(),
    }),
  ),
  pending: z.array(
    z.object({
      id: z.string(),
      name: z.string(),
      code: z.string().min(1),
      expires_at_ms: z.number(),
    }),
  ),
});
const invitationSchema = z.object({
  url: z.string(),
  expires_at_ms: z.number(),
});
export type NetworkStatus = z.infer<typeof statusSchema>;
type Invitation = z.infer<typeof invitationSchema>;
type Action =
  | { action: "configure"; enabled: boolean; remote: boolean; mdns: boolean }
  | { action: "discovery"; mdns: boolean }
  | { action: "pair" }
  | { action: "approve"; id: string; code: string }
  | { action: "reject" | "revoke"; id: string };

// Invitations and matching codes must never enter the shared query cache.
export function useNetworkAccess() {
  const [status, setStatus] = useState<NetworkStatus | "legacy" | "denied">();
  const [invitation, setInvitation] = useState<Invitation>();
  const [expired, setExpired] = useState(false);
  const [discoveryFailed, setDiscoveryFailed] = useState(false);
  const [busy, setBusy] = useState<Action["action"] | "refresh">();
  const [error, setError] = useState<string>();
  const request = useRef<{ controller: AbortController; writing: boolean }>();

  const run = useCallback(
    async (current?: NetworkStatus, action?: Action, background = false) => {
      if (request.current && (background || request.current.writing)) return;
      if (!isLocalBrowser()) {
        setStatus("denied");
        setInvitation(undefined);
        return;
      }
      request.current?.controller.abort();
      const controller = new AbortController();
      const active = { controller, writing: !!action };
      request.current = active;
      const timeout = window.setTimeout(() => controller.abort(), 15_000);
      if (!background) setBusy(action?.action ?? "refresh");
      if (action) setExpired(false);
      if (action?.action === "configure") setInvitation(undefined);
      try {
        const response = await fetch(
          new URL("/_refact/network", window.location.origin).href,
          {
            method: action ? "POST" : "GET",
            credentials: "same-origin",
            mode: "same-origin",
            redirect: "error",
            cache: "no-store",
            signal: controller.signal,
            headers: action
              ? { "Content-Type": "application/json", "X-Refact-Network": "1" }
              : undefined,
            body: action ? JSON.stringify(action) : undefined,
          },
        );
        if (request.current !== active) return;
        if (
          response.status === 403 ||
          (response.status === 404 && !current && !action)
        ) {
          setStatus(response.status === 403 ? "denied" : "legacy");
          setInvitation(undefined);
          setError(undefined);
          return;
        }
        const body: unknown = await response.json();
        if (request.current !== active) return;
        if (controller.signal.aborted) throw new Error("Request timed out");
        if (!response.ok) {
          const result = z.object({ error: z.string().min(1) }).parse(body);
          setError(result.error);
          setInvitation(undefined);
          return;
        }
        if (action?.action === "pair") {
          const next = invitationSchema.parse(body);
          const url = new URL(next.url);
          if (
            !current?.url ||
            url.origin !== new URL(current.url).origin ||
            url.pathname !== "/_refact/pair" ||
            url.username ||
            url.password ||
            url.search ||
            !url.hash ||
            url.href !== next.url ||
            next.expires_at_ms <= Date.now()
          ) {
            throw new Error("Invalid invitation");
          }
          setInvitation(next);
        } else {
          const next = statusSchema.parse(body);
          if (current && current.kind !== next.kind)
            throw new Error("Host changed");
          setStatus(next);
          if (!next.enabled || !next.remote || next.mdns) {
            setDiscoveryFailed(false);
          } else if (
            action?.action === "configure" ||
            action?.action === "discovery"
          ) {
            setDiscoveryFailed(action.mdns);
          }
          if (
            !current ||
            !next.enabled ||
            !next.remote ||
            next.pending.length ||
            next.url !== current.url ||
            next.fingerprint !== current.fingerprint
          ) {
            setInvitation(undefined);
          }
        }
        setError(undefined);
      } catch {
        if (request.current !== active) return;
        setInvitation(undefined);
        setError(
          "Could not verify network settings. Check the host connection and refresh.",
        );
      } finally {
        window.clearTimeout(timeout);
        if (request.current === active) {
          request.current = undefined;
          setBusy(undefined);
        }
      }
    },
    [],
  );

  useEffect(() => {
    void run();
    return () => {
      request.current?.controller.abort();
      request.current = undefined;
    };
  }, [run]);

  const network = typeof status === "object" ? status : undefined;
  useEffect(() => {
    if (!network || error) return;
    const refresh = () => void run(network, undefined, true);
    const active = !!invitation || network.pending.length > 0;
    const timer = network.remote
      ? window.setInterval(refresh, active ? 2000 : 15_000)
      : undefined;
    window.addEventListener("focus", refresh);
    return () => {
      window.removeEventListener("focus", refresh);
      window.clearInterval(timer);
    };
  }, [network, invitation, error, run]);

  useEffect(() => {
    if (!network) return;
    const expiry = Math.min(
      invitation?.expires_at_ms ?? Infinity,
      ...network.pending.map((p) => p.expires_at_ms),
    );
    if (!Number.isFinite(expiry)) return;
    const timer = window.setTimeout(
      () => {
        const now = Date.now();
        if (invitation && invitation.expires_at_ms <= now) {
          setInvitation(undefined);
          setExpired(true);
        }
        setStatus((previous) =>
          previous === network
            ? {
                ...network,
                pending: network.pending.filter((p) => p.expires_at_ms > now),
              }
            : previous,
        );
      },
      Math.max(0, expiry - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [network, invitation]);

  return {
    status,
    invitation,
    expired,
    discoveryFailed,
    busy,
    error,
    refresh: () => void run(network),
    change: (action: Action) => void run(network, action),
    hide: () => setInvitation(undefined),
  };
}
