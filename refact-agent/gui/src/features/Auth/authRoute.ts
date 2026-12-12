export type AuthLinkKind = "sign-in" | "invite" | "reset";

export type AuthRoute =
  | { type: "none" }
  | { type: "sign-in"; failed?: true }
  | { type: "invite"; code: string }
  | { type: "reset"; code: string }
  | { type: "invalid"; kind: AuthLinkKind };

const ROUTE_NAME = /^#\/([A-Za-z0-9_-]*)/u;
const CODE_SEGMENT = /^\/([A-Za-z0-9._~-]+)$/u;

export function parseAuthRoute(hash: string): AuthRoute {
  const kind = ROUTE_NAME.exec(hash)?.[1];
  if (kind !== "sign-in" && kind !== "invite" && kind !== "reset")
    return { type: "none" };
  const rest = hash.slice(`#/${kind}`.length);
  if (kind === "sign-in" && rest === "?error=invalid")
    return { type: "sign-in", failed: true };
  if (kind === "sign-in")
    return rest === "" ? { type: "sign-in" } : { type: "invalid", kind };
  const code = CODE_SEGMENT.exec(rest)?.[1];
  return code === undefined || code === "." || code === ".."
    ? { type: "invalid", kind }
    : { type: kind, code };
}
