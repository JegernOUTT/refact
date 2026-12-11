import { isRecord } from "../../utils/isRecord";

export type WhoamiAccount = {
  id: string;
  username: string;
  role: "admin" | "user";
};

export type WhoamiSession =
  | { mode: "off"; caller: { kind: "owner"; account: null } }
  | { mode: "on"; caller: { kind: "unauthenticated" } }
  | {
      mode: "on";
      caller: { kind: "owner"; account: WhoamiAccount & { role: "admin" } };
    }
  | { mode: "on"; caller: { kind: "account"; account: WhoamiAccount } };

export type WhoamiFailure = "unavailable" | "malformed" | "cancelled";

export type WhoamiResult =
  | { ok: true; session: WhoamiSession }
  | { ok: false; reason: WhoamiFailure };

const WHOAMI_PATH = "v1/auth/whoami";
const ACCOUNT_ID = /^[0-9a-f]{32}$/;
const USERNAME = /^[A-Za-z0-9][A-Za-z0-9._-]{1,31}$/;

function hasOwn(record: Record<string, unknown>, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(record, key);
}

function own(record: Record<string, unknown>, key: string): unknown {
  return hasOwn(record, key) ? record[key] : undefined;
}

function parseAccount(value: unknown): WhoamiAccount | null {
  if (!isRecord(value)) return null;
  const id = own(value, "id");
  const username = own(value, "username");
  const role = own(value, "role");
  if (typeof id !== "string" || !ACCOUNT_ID.test(id)) return null;
  if (typeof username !== "string" || !USERNAME.test(username)) return null;
  if (role !== "admin" && role !== "user") return null;
  return { id, username, role };
}

export function parseWhoami(value: unknown): WhoamiSession | null {
  if (!isRecord(value)) return null;
  const mode = own(value, "mode");
  const caller = own(value, "caller");
  if (!isRecord(caller)) return null;
  const kind = own(caller, "kind");
  if (mode === "off") {
    return kind === "owner" && own(caller, "account") === null
      ? { mode: "off", caller: { kind: "owner", account: null } }
      : null;
  }
  if (mode !== "on") return null;
  if (kind === "unauthenticated") {
    return hasOwn(caller, "account")
      ? null
      : { mode: "on", caller: { kind: "unauthenticated" } };
  }
  const account = parseAccount(own(caller, "account"));
  if (account === null) return null;
  if (kind === "account") {
    return { mode: "on", caller: { kind: "account", account } };
  }
  if (kind === "owner" && account.role === "admin") {
    return {
      mode: "on",
      caller: { kind: "owner", account: { ...account, role: "admin" } },
    };
  }
  return null;
}

async function requestWhoami(
  signal: AbortSignal | undefined,
): Promise<WhoamiResult> {
  let body: string;
  try {
    const response = await fetch(
      new URL(WHOAMI_PATH, window.location.href).href,
      {
        method: "GET",
        mode: "same-origin",
        credentials: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal,
      },
    );
    if (response.status !== 200) return { ok: false, reason: "unavailable" };
    body = await response.text();
  } catch {
    return { ok: false, reason: "unavailable" };
  }
  let value: unknown;
  try {
    value = JSON.parse(body);
  } catch {
    return { ok: false, reason: "malformed" };
  }
  const session = parseWhoami(value);
  return session ? { ok: true, session } : { ok: false, reason: "malformed" };
}

export async function readWhoami(signal?: AbortSignal): Promise<WhoamiResult> {
  const result = await requestWhoami(signal);
  return signal?.aborted ? { ok: false, reason: "cancelled" } : result;
}
