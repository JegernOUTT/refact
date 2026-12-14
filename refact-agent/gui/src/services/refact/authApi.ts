import { isRecord } from "../../utils/isRecord";
import { isCurrentUsersProject } from "./usersApi";

export type WhoamiAccount = {
  id: string;
  username: string;
  role: "admin" | "user";
};

export type WhoamiSession = { workspaceSyncAllowed?: boolean } & (
  | { mode: "off"; caller: { kind: "owner"; account: null } }
  | { mode: "on"; caller: { kind: "unauthenticated" } }
  | {
      mode: "on";
      caller: { kind: "owner"; account: WhoamiAccount & { role: "admin" } };
    }
  | { mode: "on"; caller: { kind: "account"; account: WhoamiAccount } }
);

export type WhoamiFailure = "unavailable" | "malformed" | "cancelled";

export type VerifiedWhoami = {
  ok: true;
  session: WhoamiSession;
  project?: {
    projectId: string | null;
    setupAllowed: boolean;
    resumeAllowed?: true;
  };
};

export type WhoamiResult =
  | VerifiedWhoami
  | { ok: false; reason: WhoamiFailure };

const WHOAMI_PATH = "v1/auth/whoami";

function hasOwn(record: Record<string, unknown>, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(record, key);
}

function own(record: Record<string, unknown>, key: string): unknown {
  return hasOwn(record, key) ? record[key] : undefined;
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}

function parseAccount(value: unknown): WhoamiAccount | null {
  if (!isRecord(value)) return null;
  const id = own(value, "id");
  const username = own(value, "username");
  const role = own(value, "role");
  if (!isNonEmptyString(id) || !isNonEmptyString(username)) return null;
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
  if (!session || !isRecord(value)) return { ok: false, reason: "malformed" };
  const workspaceSyncAllowed = own(value, "workspaceSyncAllowed");
  if (
    workspaceSyncAllowed === undefined &&
    !hasOwn(value, "projectId") &&
    !hasOwn(value, "setupAllowed") &&
    !hasOwn(value, "resumeAllowed")
  )
    return { ok: true, session };
  const projectId = own(value, "projectId");
  const setupAllowed = own(value, "setupAllowed");
  const resumeAllowed = own(value, "resumeAllowed");
  if (
    typeof setupAllowed !== "boolean" ||
    (workspaceSyncAllowed !== undefined &&
      typeof workspaceSyncAllowed !== "boolean") ||
    (workspaceSyncAllowed === true &&
      (session.caller.kind === "unauthenticated" || projectId === null)) ||
    (resumeAllowed !== undefined && (resumeAllowed !== true || setupAllowed)) ||
    ((resumeAllowed ?? setupAllowed) &&
      (session.mode !== "off" || projectId === null)) ||
    (projectId !== null &&
      (typeof projectId !== "string" ||
        !isCurrentUsersProject({ projectId, mount: window.location.pathname })))
  )
    return { ok: false, reason: "malformed" };
  const project: VerifiedWhoami["project"] = resumeAllowed
    ? { projectId, setupAllowed, resumeAllowed }
    : { projectId, setupAllowed };
  if (workspaceSyncAllowed !== undefined)
    session.workspaceSyncAllowed = workspaceSyncAllowed;
  return { ok: true, session, project };
}

export async function readWhoami(signal?: AbortSignal): Promise<WhoamiResult> {
  const result = await requestWhoami(signal);
  return signal?.aborted ? { ok: false, reason: "cancelled" } : result;
}
