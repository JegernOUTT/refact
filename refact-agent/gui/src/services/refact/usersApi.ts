import { z } from "zod";

import { parseAuthRoute } from "../../features/Auth/authRoute";
import type {
  AccessChoice,
  AccessGrant,
  AccessKey,
  AccessSaveRequest,
} from "../../features/Users/AccessSheet";
import type {
  CreateInviteRequest,
  CreatedInvite,
} from "../../features/Users/CreateInviteDialog";
import type {
  AccountSummary,
  InviteSummary,
  UserRole,
} from "../../features/Users/UsersPanel";

export interface UsersProject {
  projectId: string;
  mount: string;
}

export interface UsersData {
  accounts: AccountSummary[];
  invites: InviteSummary[];
  choices: AccessChoice[];
  grants: { accountId: string; grant: AccessGrant }[];
}

const id = z
  .string()
  .regex(/^[A-Za-z0-9._~-]+$/u)
  .refine((value) => value !== "." && value !== "..");
const role = z.enum(["admin", "user"]);
const count = z.number().int().safe().nonnegative();
const timestamp = count.max(8_640_000_000_000_000);
const summary = z
  .discriminatedUnion("kind", [
    z.object({ kind: z.literal("everything") }),
    z.object({ kind: z.literal("all_project") }),
    z.object({ kind: z.literal("selected"), chats: count, tasks: count }),
  ])
  .nullable();
const account = z.object({
  id,
  username: z.string().min(1),
  role,
  owner: z.boolean(),
  pending: z.boolean().optional(),
  access: summary,
  lastActiveAt: timestamp.nullable(),
  capabilities: z.object({
    changeRole: z.boolean(),
    resetPassword: z.boolean(),
    remove: z.boolean(),
    manageAccess: z.boolean(),
    signOutEverywhere: z.boolean().optional(),
  }),
});
const invite = z.object({
  id,
  role,
  access: summary,
  uses: z
    .object({ used: count, limit: count.positive().nullable() })
    .nullable(),
  expiresAt: z.union([timestamp, z.literal("never")]).nullable(),
});
const key = z.custom<AccessKey>(
  (value) =>
    typeof value === "string" && /^(chat|task):[^\s\p{Cc}]+$/u.test(value),
);
const grant = z.discriminatedUnion("mode", [
  z.object({ mode: z.literal("everything") }).strict(),
  z.object({ mode: z.literal("all_project") }).strict(),
  z
    .object({
      mode: z.literal("selected"),
      keys: z.array(key).refine((keys) => new Set(keys).size === keys.length),
    })
    .strict(),
]);
const choice = z.object({
  key,
  title: z.string(),
  smallName: z.string().optional(),
  topic: z.string().optional(),
  ownerAccountId: id.optional(),
});

function unique<T>(items: T[], identify: (item: T) => string) {
  return new Set(items.map(identify)).size === items.length;
}

const accounts = z.object({
  accounts: z
    .array(account)
    .refine((items) => unique(items, (item) => item.id)),
});
const invites = z.object({
  invites: z.array(invite).refine((items) => unique(items, (item) => item.id)),
});
const access = z.object({
  choices: z.array(choice).refine((items) => unique(items, (item) => item.key)),
  grants: z
    .array(z.object({ accountId: id, grant }))
    .refine((items) => unique(items, (item) => item.accountId)),
});
const itemAccess = z.object({
  users: z
    .array(
      z.object({
        id,
        username: z.string().min(1),
        granted: z.boolean(),
        everything: z.boolean(),
      }),
    )
    .refine((items) => unique(items, (item) => item.id)),
});
export type ItemUser = z.infer<typeof itemAccess>["users"][number];

const terms = {
  projectId: z.string(),
  uses: z.union([z.literal(1), z.literal(10)]),
  expiry: z.enum(["1d", "7d", "never"]),
};
const createRequest = z.discriminatedUnion("role", [
  z.object({ ...terms, role: z.literal("admin") }).strict(),
  z.object({ ...terms, role: z.literal("user"), access: grant }).strict(),
]);

export function isCurrentUsersProject({
  projectId,
  mount,
}: UsersProject): boolean {
  const { protocol, pathname } = window.location;
  return (
    (protocol === "https:" || protocol === "http:") &&
    /^[A-Za-z0-9._-]{1,128}$/u.test(projectId) &&
    projectId !== "." &&
    projectId !== ".." &&
    (mount === "/" || mount === `/p/${encodeURIComponent(projectId)}/`) &&
    pathname === mount
  );
}

function failed(): never {
  throw new Error("Users request failed");
}

function parse<T>(schema: z.ZodType<T>, value: unknown): T {
  const result = schema.safeParse(value);
  if (!result.success) failed();
  return result.data;
}

let accessVersion = 0;
const accessListeners = new Set<() => void>();

export const getAccessVersion = () => accessVersion;
export function subscribeAccessChanges(onChange: () => void) {
  accessListeners.add(onChange);
  return () => accessListeners.delete(onChange);
}

export function usersApi(
  { projectId, mount }: UsersProject,
  signal: AbortSignal,
) {
  const check = () => {
    if (signal.aborted || !isCurrentUsersProject({ projectId, mount }))
      failed();
  };

  async function request<T>(
    method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE",
    path: string,
    status: 200 | 201 | 204,
    schema: z.ZodType<T>,
    body?: unknown,
  ): Promise<T> {
    check();
    let value: unknown;
    try {
      const response = await fetch(new URL(path, window.location.href).href, {
        method,
        mode: "same-origin",
        credentials: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal,
        ...(body === undefined
          ? {}
          : {
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(body),
            }),
      });
      check();
      if (response.status !== status || response.redirected) failed();
      if (status !== 204) value = await response.json();
    } catch {
      failed();
    }
    check();
    return parse(schema, value);
  }

  function link(kind: "invite" | "reset", code: string) {
    check();
    const hash = `#/${kind}/${code}`;
    const route = parseAuthRoute(hash);
    if (route.type !== kind || route.code !== code) failed();
    return `${window.location.origin}${mount}${hash}`;
  }

  const users = "v1/users";
  const invitations = `${users}/invites`;
  const permissions = "v1/access/users";
  const itemPath = (item: AccessKey) =>
    `v1/access/items/${encodeURIComponent(parse(key, item))}`;
  const change = (
    method: "POST" | "PATCH" | "DELETE" | "PUT",
    path: string,
    body?: unknown,
  ) =>
    request(method, path, 204, z.void(), body).then(() => {
      if (method === "POST" || path.startsWith(`${invitations}/`)) return;
      accessVersion++;
      for (const notify of accessListeners) notify();
    });

  return {
    loadAccess: () => request("GET", permissions, 200, access),
    itemAccess: (item: AccessKey) =>
      request("GET", itemPath(item), 200, itemAccess),
    setItemAccess: (item: AccessKey, accountId: string, granted: boolean) =>
      change("PUT", `${itemPath(item)}/users/${parse(id, accountId)}`, {
        granted,
      }),
    async load(): Promise<UsersData> {
      const [people, links, permissionsData] = await Promise.all([
        request("GET", users, 200, accounts),
        request("GET", invitations, 200, invites),
        request("GET", permissions, 200, access),
      ]);
      check();
      return { ...people, ...links, ...permissionsData };
    },
    async createInvite(input: CreateInviteRequest): Promise<CreatedInvite> {
      if (input.projectId !== projectId) failed();
      const issued = await request(
        "POST",
        invitations,
        201,
        z.object({ id, code: z.string() }).strict(),
        parse(createRequest, input),
      );
      return { id: issued.id, url: link("invite", issued.code) };
    },
    async resetLink(accountId: string) {
      const issued = await request(
        "POST",
        `${users}/${parse(id, accountId)}/reset-link`,
        201,
        z.object({ code: z.string(), expiresAt: timestamp }).strict(),
      );
      return { url: link("reset", issued.code), expiresAt: issued.expiresAt };
    },
    async changeRole(accountId: string, next: UserRole) {
      return change("PATCH", `${users}/${parse(id, accountId)}`, {
        role: parse(role, next),
      });
    },
    async remove(accountId: string) {
      return change("DELETE", `${users}/${parse(id, accountId)}`);
    },
    async signOutEverywhere(accountId: string) {
      return change(
        "POST",
        `${users}/${parse(id, accountId)}/sign-out-everywhere`,
      );
    },
    async revokeInvite(inviteId: string) {
      return change("DELETE", `${invitations}/${parse(id, inviteId)}`);
    },
    async saveAccess(input: AccessSaveRequest) {
      if (input.projectId !== projectId) failed();
      return change("PUT", `${permissions}/${parse(id, input.accountId)}`, {
        grant: parse(grant, input.grant),
      });
    },
    disable: () => change("POST", "v1/auth/disable"),
  };
}
