import type {
  InviteLinkStatus,
  LinkStatusLoader,
  ResetLinkStatus,
} from "../../features/Auth/AuthGate";
import { parseAuthRoute } from "../../features/Auth/authRoute";
import { isRecord } from "../../utils/isRecord";

function checkFailed(): never {
  throw new Error("Could not check link");
}

function checkActive(signal: AbortSignal) {
  if (signal.aborted) checkFailed();
}

function own(record: Record<string, unknown>, key: string): unknown {
  return Object.prototype.hasOwnProperty.call(record, key)
    ? record[key]
    : undefined;
}

function optionalName(value: unknown): string | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "string" || value === "") checkFailed();
  return value;
}

function optionalCount(value: unknown, minimum: number): number | undefined {
  if (value === undefined) return undefined;
  if (
    typeof value !== "number" ||
    !Number.isSafeInteger(value) ||
    value < minimum
  )
    checkFailed();
  return value;
}

async function requestStatus(
  kind: "invite" | "reset",
  code: string,
  signal: AbortSignal,
): Promise<Record<string, unknown>> {
  const route = parseAuthRoute(`#/${kind}/${code}`);
  if (route.type !== kind || route.code !== code) checkFailed();
  checkActive(signal);

  let value: unknown;
  try {
    const path = `v1/auth/${kind}/${route.code}`;
    const response = await fetch(new URL(path, window.location.href).href, {
      method: "GET",
      mode: "same-origin",
      credentials: "same-origin",
      cache: "no-store",
      redirect: "error",
      signal,
    });
    checkActive(signal);
    if (response.status === 404 || response.status === 410) {
      return { status: "unavailable" };
    }
    if (response.status !== 200) checkFailed();
    value = await response.json();
  } catch {
    checkFailed();
  }
  checkActive(signal);
  if (!isRecord(value)) checkFailed();
  const echo = own(value, "code");
  if (echo !== undefined && echo !== code) checkFailed();
  return value;
}

export const loadInvite: LinkStatusLoader<InviteLinkStatus> = async (
  code,
  signal,
) => {
  const value = await requestStatus("invite", code, signal);
  const status = own(value, "status");
  const inviter = optionalName(own(value, "inviter"));
  if (status === "unavailable") {
    return inviter === undefined ? { status } : { status, inviter };
  }
  const role = own(value, "role");
  if (status !== "ready" || (role !== "admin" && role !== "user"))
    checkFailed();
  const usesLeft = optionalCount(own(value, "usesLeft"), 1);
  const expiresInSeconds = optionalCount(own(value, "expiresInSeconds"), 0);
  const invite: InviteLinkStatus = { status, role };
  if (inviter !== undefined) invite.inviter = inviter;
  if (usesLeft !== undefined) invite.usesLeft = usesLeft;
  if (expiresInSeconds !== undefined)
    invite.expiresInSeconds = expiresInSeconds;
  return invite;
};

export const loadReset: LinkStatusLoader<ResetLinkStatus> = async (
  code,
  signal,
) => {
  const value = await requestStatus("reset", code, signal);
  const status = own(value, "status");
  if (status === "unavailable") return { status };
  if (status !== "ready") checkFailed();
  const account = optionalName(own(value, "account"));
  return account === undefined ? { status } : { status, account };
};
